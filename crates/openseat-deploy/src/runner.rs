//! Runs of job-kind spaces: requesting, waiting in turn, starting,
//! watching, ending, publishing and retrying.
//!
//! A run is a row in the database from the moment it is asked for. One
//! task of this process, the scheduler, starts waiting runs as the limits
//! allow; one task per run that is going watches it until it has ended and
//! records how. Nothing about a run is kept in memory alone: a Hub that
//! starts finds the rows, and the units, of the Hub before it
//! ([`Deployer::resume_runs`]).
//!
//! The time limit of a run belongs to its unit, not to this code, so it
//! holds while no Hub is running.

use crate::deploy_log::DeployLog;
use crate::output::{NotPublishable, OutputIndex, REFUSED};
use crate::spec_builder::run_spec;
use crate::util::internal;
use crate::{Deployer, locked};
use openseat_dispatch::RunReservation;
use openseat_exec::RunRef;
use openseat_exec::set::{BackendState, Budget};
use openseat_store::model::{
    Admitted, DeploymentState, EndWrites, Ended, EndedRun, Firing, Millis, NodeId, Output, Run,
    RunGate, Space, SpaceKind, StrayUnit, TakeGate, Taken, Version,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::LogStream;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::api::spaces::SpaceState;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::id::{DeploymentId, InstanceId, OutputId, RunId, SpaceId, UserId, VersionId};
use openseat_types::params::ParamValues;
use openseat_types::plan::{EnvironmentPlan, JobPlan, VersionPlan};
use openseat_types::settings::{
    Concurrency, EffectiveSettings, SettingsFor, SpaceSettings, resolve_for,
};
use openseat_types::spec::RunSpec;
use openseat_types::spec::{OutputTree, RunEnd, RunFinished, RunStatus};
use serde_json::json;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, watch};

/// How often a write that lost a race for a row is tried again.
const CAS_ATTEMPTS: usize = 8;

/// What a write as a run's holder answers when the run's row names
/// another member (C83): nothing was written, and the run and what it
/// left are not this member's to touch.
fn not_this_members(id: RunId) -> Error {
    Error::new(
        ErrorCode::ConflictRevision,
        format!("run `{id}` is held by another member of the cluster; nothing was written"),
    )
}

/// The gate the store applies when a waiting run is taken (C84): the
/// space's limit, and one run of each variant at a time unless runs
/// overlap.
fn take_gate(run: &Run, settings: &EffectiveSettings, per_space: u32) -> TakeGate {
    let concurrency = settings.concurrency;
    // A space kept on one member is run by its holder, a deployment's
    // render included (C75, C102).
    let one = settings.nodes == openseat_types::settings::Nodes::One;
    match run.trigger {
        // It belongs to its deployment, not to `concurrency`.
        RunTrigger::Deploy | RunTrigger::Rollback | RunTrigger::Migrate => TakeGate {
            one,
            per_space: None,
            concurrency: Concurrency::Allow,
        },
        // An activation's refresh is not held by `concurrency`, only by
        // the space's limit (C18).
        RunTrigger::Refresh => TakeGate {
            one,
            per_space: Some(per_space),
            concurrency: Concurrency::Allow,
        },
        // `skip` and `queue`: one run of each variant at a time, and the
        // space's runs together within `limits.runs_per_space`.
        _ => TakeGate {
            one,
            per_space: Some(per_space),
            concurrency,
        },
    }
}

/// Whether `row` holds the end `sent`: the same state, reason and end
/// time, which this process chose (C41).
fn is_the_end_sent(row: &Run, sent: &Run) -> bool {
    row.state == sent.state && row.reason == sent.reason && row.finished_at == sent.finished_at
}

/// What the task that carries a run knows of itself (stage 5, C116(8),
/// C124(9)): the member that held the run when the task began, as which
/// alone it writes the run's end, its output's record and its
/// publication; and the number of the member this process was then.
#[derive(Clone)]
struct Watcher {
    holder: String,
    generation: u64,
    /// In [`Jobs::carried`] alone: the task is gone, and it left the
    /// run unfinished because this process had become another member.
    left: bool,
    /// In [`Jobs::carried`] alone: the unit the run has now, kept here
    /// for a stop when the store cannot be asked (C124(8)).
    instance: Option<InstanceId>,
}

/// How long the taking back of an earlier member's runs waits, for each
/// run, for the task that carried it to be gone. A run whose task takes
/// longer is taken up again as soon as the task is gone, after the
/// taking back has returned.
const TAKE_BACK_WAIT: Duration = Duration::from_secs(5);

/// How often the taking up of runs, at a start or for an earlier member,
/// asks a store that does not answer.
const TAKE_BACK_TRIES: u32 = 6;

tokio::task_local! {
    /// Set for the task that carries a run, and for no other.
    static WATCHER: Watcher;
}

/// What this process keeps about runs. All of it can be made again from
/// the database.
pub(crate) struct Jobs {
    /// Raised each time this process becomes another member (C124(9)).
    /// The task of a run keeps the number of its spawn; once the number
    /// is higher, the task stops as one of a Hub that let go of its
    /// runs: it stops nothing, records nothing and removes nothing.
    pub(crate) generation: std::sync::atomic::AtomicU64,
    /// Held while a request is admitted and while waiting runs are
    /// started, so that two requests cannot both find room for one.
    admit: tokio::sync::Mutex<()>,
    pub(crate) wake: Notify,
    /// One per run that is not over and that this process knows.
    pub(crate) done: Mutex<HashMap<RunId, watch::Sender<bool>>>,
    /// The version of a run that belongs to a deployment. It is stored
    /// only when the deployment activates it.
    versions: Mutex<HashMap<RunId, Version>>,
    /// Runs a task of this process is watching.
    watched: Mutex<HashSet<RunId>>,
    /// Runs whose rows name this process and that it left as they are, for
    /// a node of the newer release ([`Deployer::leaves_run`]).
    elsewhere: Mutex<HashSet<RunId>>,
    /// The task of each watched run: the member it carries the run for.
    /// The entry of a task that stopped because this process became
    /// another member stays, marked, until that member's runs are taken
    /// back (stage 5, C129(1)).
    carried: Mutex<HashMap<RunId, Watcher>>,
    /// Woken each time a task that carried a run is gone.
    left: Notify,
    /// The space whose run was started last, for taking turns.
    turn: Mutex<Option<SpaceId>>,
    started: AtomicBool,
    /// Set when this process is to stop looking after runs.
    released: AtomicBool,
    /// The last directory the last sweep tried, when that sweep stopped
    /// before the end. The next one goes on after it.
    swept_to: Mutex<Option<RunId>>,
    /// Runs found going on a stopped backend at a start whose cancel
    /// failed. Each pass of the scheduler cancels them again until it is
    /// done; `admin status` names them meanwhile.
    uncancelled: Mutex<BTreeMap<RunId, Uncancelled>>,
    /// Runs found going at a start on a backend whose state was not known.
    /// They are not cancelled for it (C136(4)); each pass of the scheduler
    /// reads the state again, and `admin status` names them meanwhile.
    unknown: Mutex<BTreeMap<RunId, Uncancelled>>,
    /// Waiting runs the scheduler found held because their backend
    /// refuses its runtime, each with its backend and the refusal: said
    /// once in the log (C148(2)), and shown as the reason of the wait
    /// where the run is shown, while the backend refuses (C149(4),
    /// C150(2)).
    held_on_refusal: Mutex<HashMap<RunId, (String, String)>>,
    /// Runs let through as the test of a refusal of the runtime, each with
    /// its backend, until this process no longer carries them (C149(1)):
    /// one per backend at a time.
    testing: Mutex<HashMap<RunId, String>>,
    /// When the runs of each space and variant were last the test of
    /// each backend, in the order of `tests`: the next test is the
    /// waiting one whose turn was longest ago (C150(5), C151(7)).
    last_test: Mutex<HashMap<String, Turns>>,
    /// Counts the test starts.
    tests: std::sync::atomic::AtomicU64,
    /// Runs that wait again while what their test start left is removed
    /// (C150(1)): none is started meanwhile.
    clearing: Mutex<HashSet<RunId>>,
    /// Runs that wait, queued, because what an earlier start of each left
    /// on its backend cannot be removed yet (C152(3)): how often its
    /// start was so answered, and the backend's words. The run is shown
    /// with them, and `run.started` is not written again for it.
    earlier: Mutex<HashMap<RunId, (u32, String)>>,
    pub index: OutputIndex,
    /// Held from reading what a space serves to remembering it, so that
    /// of two refreshes the one that read last also writes last.
    pub(crate) refresh: tokio::sync::Mutex<()>,
}

/// When each space and variant was last the test of a backend, by the
/// count of tests (C151(7)).
type Turns = HashMap<(SpaceId, String), u64>;

/// Takes a run out of [`Jobs::clearing`] when it is dropped, however the
/// removal it stands for ended (C151(6)).
struct Clearing<'a>(&'a Jobs, RunId);

impl Drop for Clearing<'_> {
    fn drop(&mut self) {
        locked(&self.0.clearing).remove(&self.1);
    }
}

impl Jobs {
    /// A run of this space and variant is the test of the backend now.
    fn tested_now(&self, on: &str, space: SpaceId, variant: &str) {
        let turn = self.tests.fetch_add(1, Ordering::SeqCst) + 1;
        locked(&self.last_test)
            .entry(on.to_owned())
            .or_default()
            .insert((space, variant.to_owned()), turn);
    }

    /// Whether this process stopped looking after runs and schedules.
    /// For the task of a run, also whether this process has become
    /// another member since the task began (C124(9)): the run is then
    /// not that task's to end.
    pub(crate) fn released(&self) -> bool {
        self.released.load(Ordering::SeqCst)
            || WATCHER
                .try_with(|watcher| watcher.generation != self.generation.load(Ordering::SeqCst))
                .unwrap_or(false)
    }

    /// Whether the task that asks carries a run for a member that this
    /// process no longer is (C124(9)).
    fn superseded(&self) -> bool {
        WATCHER
            .try_with(|watcher| watcher.generation != self.generation.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    /// The task that carried `id` with the number `generation` is gone.
    /// With `unfinished`, it left the run to the taking back of its
    /// member's runs, and its entry stays for that.
    fn task_gone(&self, id: RunId, generation: u64, unfinished: bool) {
        {
            let mut carried = locked(&self.carried);
            if carried
                .get(&id)
                .is_some_and(|task| task.generation == generation)
            {
                if unfinished {
                    if let Some(task) = carried.get_mut(&id) {
                        task.left = true;
                    }
                } else {
                    carried.remove(&id);
                }
            }
        }
        self.left.notify_waiters();
    }

    pub fn new() -> Self {
        Self {
            generation: std::sync::atomic::AtomicU64::new(0),
            admit: tokio::sync::Mutex::new(()),
            wake: Notify::new(),
            done: Mutex::new(HashMap::new()),
            versions: Mutex::new(HashMap::new()),
            elsewhere: Mutex::new(HashSet::new()),
            watched: Mutex::new(HashSet::new()),
            carried: Mutex::new(HashMap::new()),
            left: Notify::new(),
            turn: Mutex::new(None),
            started: AtomicBool::new(false),
            released: AtomicBool::new(false),
            swept_to: Mutex::new(None),
            uncancelled: Mutex::new(BTreeMap::new()),
            unknown: Mutex::new(BTreeMap::new()),
            held_on_refusal: Mutex::new(HashMap::new()),
            testing: Mutex::new(HashMap::new()),
            last_test: Mutex::new(HashMap::new()),
            earlier: Mutex::new(HashMap::new()),
            tests: std::sync::atomic::AtomicU64::new(0),
            clearing: Mutex::new(HashSet::new()),
            index: OutputIndex::default(),
            refresh: tokio::sync::Mutex::new(()),
        }
    }
}

/// What a job-kind space is doing, for `openseat status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobStatus {
    pub state: SpaceState,
    pub current_output: Option<Output>,
    /// The most recent run of the default rendering, whatever its state.
    pub last_run: Option<Run>,
}

/// A run going on a stopped backend that could not be cancelled yet.
#[derive(Clone, Debug)]
struct Uncancelled {
    space: SpaceId,
    backend: String,
    /// How often the cancel was tried, and why the last try failed.
    tries: u32,
    error: String,
    at: Millis,
}

/// What became of the runs a Hub found at start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResumeReport {
    /// Runs that were going and are watched again.
    pub watched: Vec<RunId>,
    /// Runs of a deployment or rollback that the stopped Hub was carrying
    /// out. They are ended: nothing would activate their version.
    pub abandoned: Vec<RunId>,
    /// Runs that wait, as before.
    pub waiting: usize,
    /// Runs found going on a stopped backend, which are cancelled now
    /// (among `watched`, which records how they end).
    pub stopped: Vec<RunId>,
    /// Runs found going on a stopped backend whose cancel failed (among
    /// `watched`). The scheduler's passes cancel them again until it is
    /// done, and `admin status` names them meanwhile.
    pub uncancelled: Vec<RunId>,
    /// Runs found going on a backend whose state is not known (among
    /// `watched`). They are not cancelled: how they end is read from the
    /// backend, and they are cancelled only once the backend is found
    /// stopped (C136(4)).
    pub unknown: Vec<RunId>,
    /// Runs of spaces this release does not run, going or waiting:
    /// neither watched, started nor ended, for a node of the newer
    /// release. Runs of interrupted deployments whose space cannot be read
    /// are among them, for the next start.
    pub left: Vec<RunId>,
}

/// What the store records of the backend a run found going is on.
enum OnBackend {
    /// Open, closed, or none recorded: the run goes on.
    Going,
    /// Stopped: the run is cancelled (C59).
    Stopped(String),
    /// Not known (C129(4)): the run goes on, and nothing is decided.
    Unknown(String),
}

/// How long the start of a Hub waits, in all, for the stops of the units
/// of interrupted deployments, which are asked all at once (C136(5)).
/// systemd may take 55 s to stop one unit whose processes do not end.
const RESUME_STOP_LIMIT: Duration = Duration::from_secs(20);

/// What a sweep of the runs directory did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Directories of runs that are over, or that the database does not
    /// know, which were removed.
    pub removed: Vec<RunId>,
    /// Those that could not be removed, with why. A later sweep tries
    /// again.
    pub failed: Vec<(RunId, String)>,
    /// Directories left for a later sweep because this one had removed
    /// as many as one sweep removes, or had failed to remove as many.
    pub postponed: usize,
    /// Entries of the runs directory that are not named by a run's id.
    /// They are left alone.
    pub unknown: usize,
}

/// Everything a run is made from.
#[derive(Clone)]
struct Context {
    space: Space,
    version: Version,
    job: JobPlan,
    settings: EffectiveSettings,
}

/// Why a run's context could not be had.
enum ContextError {
    /// The store answered: the space or the version is not there, or what
    /// is there makes no run. The run cannot go on.
    Definite(Error),
    /// The store could not be read. That says nothing about the run, which
    /// is not ended for it (C137(8)): its context is read again later.
    Unread(Error),
}

impl ContextError {
    fn into_error(self) -> Error {
        match self {
            ContextError::Definite(error) | ContextError::Unread(error) => error,
        }
    }
}

/// The backend a version's runs start on. A version recorded on none has
/// its runs refused: nothing falls to another backend.
fn backend_of(version: &Version) -> Result<&str> {
    version.backend.as_deref().ok_or_else(|| {
        openseat_exec::error::Error::Unassigned(format!("the version `{}`", version.id)).into()
    })
}

/// The name a run's budget is looked up by. A version recorded on none
/// counts against the host; its run is refused at its start.
fn budget_of(version: &Version) -> &str {
    version.backend.as_deref().unwrap_or_default()
}

/// Whether `error` says that the run's backend is not recorded, or not
/// configured: the backend was not asked, and nothing is known of the run.
fn on_no_backend(error: &Error) -> bool {
    matches!(
        openseat_exec::error::Error::of(error),
        Some(openseat_exec::error::Error::Unassigned(_) | openseat_exec::error::Error::Missing(_))
    )
}

/// How long after a run's time limit and the grace of its stop the Hub
/// still waits for the backend to say how the run ended.
const UNIT_END_MARGIN: Millis = 60_000;

/// How long a migration waits before its deployment's log says so.
const WAIT_IS_SAID: Millis = 1_000;

/// After how long a migration that no deployment names is ended.
const UNNAMED_IS_OVER: Millis = 60_000;

/// The runs a space's status looks through, a page at a time, for the
/// newest run of the default rendering.
const JOB_STATUS_PAGE: u32 = 64;
const JOB_STATUS_PAGES: usize = 16;

/// How long after a failed start a unit may still be made: more than
/// the helper's own limit for one call.
const LATE_START_MARGIN: Millis = 60_000;

fn millis(duration: Duration) -> Millis {
    Millis::try_from(duration.as_millis()).unwrap_or(Millis::MAX)
}

/// The code of a run whose output could not be stored or published: a
/// full disk is `storage.no_space`, which is not retried; anything else
/// is `run.lost`, which is.
fn lost_unless_full(error: &Error) -> ErrorCode {
    if error.code == ErrorCode::StorageNoSpace {
        ErrorCode::StorageNoSpace
    } else {
        ErrorCode::RunLost
    }
}

/// How a run ended, before it is stored.
#[derive(Clone)]
struct Ending {
    state: RunState,
    reason: Option<ErrorCode>,
    message: Option<String>,
    exit_code: Option<i32>,
    /// The run was given up, not seen to end: its unit may still be
    /// running, or nobody knows how far it got. Such a run is never
    /// retried, whatever `retries` says: a second copy of a script must
    /// not start while the first may still go.
    given_up: bool,
    /// What the event of the end says of its cause beyond the code: the
    /// run was stopped at its moving deadline (C79, C101).
    detail: Option<&'static str>,
    /// The run ends with a refusal's code and is tried again under the
    /// job's retries all the same, with an attempt used: its backend's
    /// kind refused its runtime after it started and stopped it (C146(4)),
    /// tried again once the refusal has ended, or the kind refused it
    /// before it made anything, for a passing state of the host (C147(1)).
    /// A run refused because a refusal of the runtime stands does not end
    /// at all: it waits again (C149(1), C149(2)).
    retried_on_refusal: bool,
}

impl Ending {
    fn failed(reason: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            state: match reason {
                ErrorCode::RunTimedOut => RunState::TimedOut,
                ErrorCode::RunCancelled => RunState::Cancelled,
                ErrorCode::RunLost => RunState::Lost,
                _ => RunState::Failed,
            },
            reason: Some(reason),
            message: Some(message.into()),
            exit_code: None,
            given_up: false,
            detail: None,
            retried_on_refusal: false,
        }
    }
}

/// How the task that carried a run left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Carried {
    /// The run is over, or left to the next Hub.
    Over,
    /// The run is `queued` again: its start left nothing started
    /// (C149(1), C149(2)).
    WaitsAgain,
}

/// Whether a run that ended as `run` is tried again: it failed or was
/// lost, or was refused in a way that is tried again (C146(4), C147(1)),
/// was not given up, was started by a schedule, the API, the space itself
/// or a retry, and has attempts left. `retries` is `None` where the caller
/// never tries again.
fn will_retry(run: &Run, ending: &Ending, retries: Option<u32>) -> bool {
    let Some(retries) = retries else {
        return false;
    };
    let tried_again = match run.trigger {
        RunTrigger::Api | RunTrigger::Retry | RunTrigger::SelfAccess | RunTrigger::Schedule => true,
        // A deployment's render fails the deployment; a refresh leaves the
        // variant's earlier output until the next firing or activation
        // (C34).
        // `Unknown` is never stored; if it were met, nothing is repeated
        // on a guess.
        RunTrigger::Deploy
        | RunTrigger::Rollback
        | RunTrigger::Migrate
        | RunTrigger::Refresh
        | RunTrigger::Unknown => false,
    };
    let retried = match run.reason {
        Some(ErrorCode::RunFailed | ErrorCode::RunLost) => true,
        _ => ending.retried_on_refusal,
    };
    !ending.given_up && retried && tried_again && run.attempt <= i64::from(retries)
}

/// The end of a run that was cancelled while it went, whatever else
/// ended it: its exit code is kept, and its output is not published.
fn cancelled_ending(ending: &Ending) -> Ending {
    let message = match (&ending.state, &ending.message) {
        (RunState::Succeeded, _) | (_, None) => {
            "the run was cancelled; its output, if any, is not published".to_owned()
        }
        (_, Some(message)) => format!("the run was cancelled; {message}"),
    };
    Ending {
        exit_code: ending.exit_code,
        ..Ending::failed(ErrorCode::RunCancelled, message)
    }
}

/// Whether a backend's refusal to start a run shows that no unit was
/// made: `run.failed`, which every backend answers for a run it cannot
/// start before it makes anything (an empty command), and busy. Any other
/// error, such as a helper that did not answer in time, may come after
/// the unit was made, or while it is still being made.
fn start_made_nothing(error: &Error) -> bool {
    error.code == ErrorCode::RunFailed
        // The helper answers busy before it makes anything for the run
        // (C136(6)).
        || matches!(
            openseat_exec::error::Error::of(error),
            Some(openseat_exec::error::Error::Busy(_))
        )
}

/// How long a run waits, queued, after its start waited out the test of
/// untried sources of liveness on another start, before it is chosen
/// again (C152(4)): its working copy and its container are not made
/// anew in a loop while that test goes on.
const GATE_PAUSE: Duration = Duration::from_secs(15);

/// The first wait of a run whose start could not remove what an earlier
/// start of it left, before it is chosen again; doubled each time, up to
/// [`EARLIER_TRY_WAIT`] (C152(3)).
const EARLIER_TRY_PAUSE: Duration = Duration::from_secs(30);

/// The longest wait between two starts of a run whose earlier try
/// cannot be removed.
const EARLIER_TRY_WAIT: Duration = Duration::from_secs(600);

/// How long a start that the backend answers busy is asked again, in all.
const BUSY_START_LIMIT: Duration = Duration::from_secs(600);

/// The longest wait between two tries of a start that was answered busy.
const BUSY_START_WAIT: Duration = Duration::from_secs(30);

/// How many tries of finishing a run whose output is kept fail before the
/// error is said, in the run's log and in the Hub's (R3). The tries go on
/// after it, [`FINISH_WAIT`] apart at most: the run stays to be finished,
/// and its tree stays where the backend keeps it, until a try succeeds,
/// the run is cancelled, or the Hub lets go of its runs.
const FINISH_TRIES: u32 = 5;

/// The longest wait between two tries of finishing a run (R3).
const FINISH_WAIT: Duration = Duration::from_secs(60);

fn not_a_job(space: &Space) -> Error {
    if !space.has_type() {
        return crate::no_type_yet(space);
    }
    Error::new(
        ErrorCode::RequestInvalid,
        format!(
            "space `{}` is a service of type `{}`; only scripts and documents have runs",
            space.name, space.content_type
        ),
    )
}

/// Values of parameters by name, as a request gives them.
pub type Values = serde_json::Map<String, serde_json::Value>;

/// What a request for a run gives beside the space (stage 3d).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunRequest {
    /// Values for some of the space's parameters. Empty: the defaults.
    pub params: Values,
    /// The variant to render, by name. Its values are the settings'; with
    /// `params` as well, the request is refused (`params.invalid`).
    pub variant: Option<String>,
}

/// The object of a run's complete values.
fn object(json: serde_json::Value) -> Values {
    match json {
        serde_json::Value::Object(map) => map,
        _ => Values::new(),
    }
}

/// The complete values of a run of the variant `name`: its values in the
/// space's settings, checked against the version, the rest at their
/// defaults.
///
/// Errors: `params.invalid` for values given as well; `variants.unknown`
/// for a name the settings do not have; `variants.invalid` for values that
/// no longer fit, which a deployment refuses before they are set.
fn variant_values(
    space: &Space,
    version: &Version,
    name: &str,
    given: &Values,
) -> Result<ParamValues> {
    if !given.is_empty() {
        return Err(Error::new(
            ErrorCode::ParamsInvalid,
            "a run takes either `variant` or `params`, not both: a variant's values are those \
             of the project file",
        ));
    }
    let Some(variant) = space
        .settings
        .variants
        .iter()
        .find(|(known, _)| known.as_str() == name)
        .map(|(_, variant)| variant)
    else {
        return Err(Error::new(
            ErrorCode::VariantsUnknown,
            format!(
                "space `{}` has no variant `{}`; the variants are those of its project file",
                space.name,
                openseat_types::params::shown_name(name)
            ),
        ));
    };
    version.params.complete(&variant.given()).map_err(|e| {
        Error::new(
            ErrorCode::VariantsInvalid,
            format!("`[variants.{name}]`: {}", e.message),
        )
    })
}

fn no_run(id: RunId) -> Error {
    Error::new(
        ErrorCode::RequestNotFound,
        format!("there is no run `{id}`; its record may be past `runs_kept`"),
    )
}

impl<S: Store + 'static> Deployer<S> {
    /// The settings a run of this version uses: the space's own while the
    /// version is the active one, otherwise those the version came with.
    fn job_settings(
        &self,
        space: &Space,
        version: &Version,
        job: &JobPlan,
    ) -> Result<EffectiveSettings> {
        let own: &SpaceSettings = if space.active_version_id == Some(version.id) {
            &space.settings
        } else {
            &version.settings
        };
        self.resolve_job(own, &job.defaults)
    }

    /// Decides the settings of a job and checks them.
    pub(crate) fn resolve_job(
        &self,
        settings: &SpaceSettings,
        defaults: &SpaceSettings,
    ) -> Result<EffectiveSettings> {
        let config = &self.inner.config;
        let effective = resolve_for(
            SettingsFor::Job,
            settings,
            defaults,
            &config.server_defaults,
            &config.operator_limits,
        )?;
        if effective.command.is_some() {
            return Err(Error::new(
                ErrorCode::SettingsInvalid,
                "`[launch] command` does not apply to a script or a document: what a run \
                 starts is decided by the content type",
            ));
        }
        Ok(effective)
    }

    async fn context(&self, run: &Run) -> Result<Context> {
        self.read_context(run)
            .await
            .map_err(ContextError::into_error)
    }

    /// The run's context, or why it cannot be had: a definite answer of
    /// the store (the space or the version is not there, or what is there
    /// makes no run), or a read that failed and says nothing about the run
    /// (C137(8)).
    async fn read_context(&self, run: &Run) -> std::result::Result<Context, ContextError> {
        let unread = |e: StoreError| ContextError::Unread(Error::from(e));
        let space = self
            .inner
            .store
            .space(run.space_id)
            .await
            .map_err(unread)?
            .ok_or_else(|| {
                ContextError::Definite(Error::new(
                    ErrorCode::RequestNotFound,
                    format!(
                        "there is no space `{}`; it may have been deleted",
                        run.space_id
                    ),
                ))
            })?;
        let pending = locked(&self.inner.jobs.versions).get(&run.id).cloned();
        let version = match pending {
            Some(version) => version,
            None => self
                .inner
                .store
                .version(run.version_id)
                .await
                .map_err(unread)?
                .ok_or_else(|| {
                    ContextError::Definite(Error::new(
                        ErrorCode::RunLost,
                        format!(
                            "version {} is no longer kept, so the run cannot start",
                            run.version_number
                        ),
                    ))
                })?,
        };
        // A version of the next release, which this release cannot read, is
        // like a store that cannot be read: the run is kept and its context
        // is read again, by a node that understands the version (C13, §7).
        if let Some(column) = version.not_understood {
            return Err(ContextError::Unread(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "version {} was written by a newer release: its {column} cannot be read here",
                    version.number
                ),
            )));
        }
        let no_job = || ContextError::Definite(not_a_job(&space));
        let (job, mut settings) = match (run.trigger, &version.plan) {
            // The one run of a service: the migration of the version a
            // deployment is about to start, with that version's settings,
            // as its first instance gets them.
            (RunTrigger::Migrate, VersionPlan::Service(plan)) => {
                let job = crate::migration::job_of(plan).ok_or_else(no_job)?;
                let mut settings = crate::spec_builder::effective_settings(
                    &version.settings,
                    plan,
                    &self.inner.config,
                )
                .map_err(ContextError::Definite)?;
                settings.run_timeout = openseat_types::units::Duration::from_millis(
                    u64::try_from(self.inner.config.runs.migrate_timeout.as_millis())
                        .unwrap_or(u64::MAX),
                );
                (job, settings)
            }
            (RunTrigger::Migrate, VersionPlan::Job(_)) => return Err(no_job()),
            _ => {
                let job = version.plan.job().cloned().ok_or_else(no_job)?;
                let settings = self
                    .job_settings(&space, &version, &job)
                    .map_err(ContextError::Definite)?;
                (job, settings)
            }
        };
        // A run that started keeps the time limit it started with (L3 of
        // the third review): a later change of `run_timeout` neither moves
        // its unit's limit nor the Hub's bound on that unit.
        if let Some(limit) = run.time_limit {
            settings.run_timeout =
                openseat_types::units::Duration::from_millis(u64::try_from(limit).unwrap_or(0));
        }
        Ok(Context {
            space,
            version,
            job,
            settings,
        })
    }

    pub(crate) fn run_done(&self, id: RunId) {
        if let Some(done) = locked(&self.inner.jobs.done).remove(&id) {
            let _ = done.send(true);
        }
        locked(&self.inner.jobs.versions).remove(&id);
        locked(&self.inner.jobs.earlier).remove(&id);
        self.inner.jobs.wake.notify_one();
    }

    /// The member as which this task writes a run (C83): for the task
    /// that carries a run, the member that held it when the task began;
    /// else the member this process is now.
    pub(crate) fn holder(&self) -> NodeId {
        NodeId(
            WATCHER
                .try_with(|watcher| watcher.holder.clone())
                .unwrap_or_else(|_| self.node_id()),
        )
    }

    /// Whether a run that names the member `node` is on this process's
    /// hands: the member it is now, or one it was before a rejoin.
    fn of_this_process(&self, node: &str) -> bool {
        node == self.node_id() || locked(&self.inner.earlier).iter().any(|was| was == node)
    }

    /// Whether this process left the run as it is, at its start or after a
    /// rejoin, though the run's row names it: a run of a space this
    /// release does not run. Nothing here watches or ends it, no limit
    /// counts it, and a drain does not wait for it.
    pub fn leaves_run(&self, id: RunId) -> bool {
        locked(&self.inner.jobs.elsewhere).contains(&id)
    }

    /// Whether a run found at a start or after a rejoin is left as it is,
    /// which is then remembered. One whose space's row cannot be decoded is
    /// taken up as ever, but for the run of a deployment nothing here waits
    /// for: that would be stopped, and is left instead. The run of a
    /// deployment of this process is never left: only this process can end
    /// it.
    ///
    /// A store that does not answer is asked `tries` times in all, and its
    /// error is then the answer: a run left for that would be watched by
    /// nothing until the next start.
    async fn leave_run(&self, run: &Run, tries: u32) -> Result<bool> {
        let of_deployment = run.trigger.is_a_step();
        let leave = if of_deployment && locked(&self.inner.jobs.versions).contains_key(&run.id) {
            false
        } else {
            let mut read = self.stored_left_to_newer(run.space_id).await;
            for _ in 1..tries {
                if !matches!(&read, Err(e) if !e.is_lasting()) {
                    break;
                }
                tokio::time::sleep(crate::util::end_reread_wait()).await;
                read = self.stored_left_to_newer(run.space_id).await;
            }
            match read {
                Ok(true) => {
                    tracing::info!(
                        run = %run.id,
                        space = %run.space_id,
                        "a run of a space whose owner this release cannot read is left as it \
                         is for a node of the newer release"
                    );
                    true
                }
                Ok(false) => false,
                Err(e) if e.is_corrupt() => {
                    if of_deployment {
                        tracing::warn!(
                            run = %run.id,
                            space = %run.space_id,
                            "the run of an interrupted deployment is left as it is, since its \
                             space cannot be read: {e}"
                        );
                    }
                    of_deployment
                }
                Err(e) => {
                    let e = Error::from(e);
                    return Err(Error::new(
                        e.code,
                        format!(
                            "the space of run `{}` cannot be read: {}",
                            run.id, e.message
                        ),
                    ));
                }
            }
        };
        let mut elsewhere = locked(&self.inner.jobs.elsewhere);
        if leave {
            elsewhere.insert(run.id);
        } else {
            elsewhere.remove(&run.id);
        }
        Ok(leave)
    }

    /// Makes the run known to this process and returns what becomes
    /// true when it is over.
    pub(crate) fn track(&self, id: RunId) -> watch::Receiver<bool> {
        locked(&self.inner.jobs.done)
            .entry(id)
            .or_insert_with(|| watch::channel(false).0)
            .subscribe()
    }

    pub(crate) fn new_run(
        &self,
        space: &Space,
        version: &Version,
        trigger: RunTrigger,
        user: Option<UserId>,
    ) -> Run {
        let now = self.now();
        Run {
            id: RunId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            space_id: space.id,
            version_id: version.id,
            version_number: version.number,
            trigger,
            retry_of: None,
            attempt: 1,
            requested_by: user,
            state: RunState::Queued,
            not_before: None,
            exit_code: None,
            reason: None,
            message: None,
            started_at: None,
            finished_at: None,
            instance_id: None,
            time_limit: None,
            node_id: self.node_id(),
            scheduled_for: None,
            // The defaults; a request that gives values replaces them.
            params: (!version.params.is_empty())
                .then(|| object(version.params.defaults().to_json_value())),
            params_given: false,
            variant: String::new(),
            has_deadline: false,
            hook_id: None,
        }
    }

    /// Asks for a run of the space's active version. The run is stored in
    /// the state `queued` and started as soon as the limits allow.
    ///
    /// Errors: `request.invalid` for a space that is a service;
    /// `space.not_deployed`; `run.already_active` when the space's
    /// `concurrency` is `skip` and a run of it is queued or running;
    /// `run.queue_full` when `limits.run_queue` runs of it wait already.
    ///
    /// The caller's right to start a run is checked by the API.
    pub async fn request_run(&self, space_id: SpaceId, user: Option<UserId>) -> Result<Run> {
        self.request_run_by(space_id, user, RunTrigger::Api).await
    }

    /// As [`Self::request_run`], recording what asked for the run.
    pub async fn request_run_by(
        &self,
        space_id: SpaceId,
        user: Option<UserId>,
        trigger: RunTrigger,
    ) -> Result<Run> {
        self.request_run_with(space_id, user, &RunRequest::default(), trigger)
            .await
    }

    /// As [`Self::request_run_by`], with what the request gives (stage 3d).
    ///
    /// Errors beside those of [`Self::request_run`]: `params.use_variant`
    /// for values on a type whose runs publish output; `params.owner_only`
    /// for values from anyone but the owner on a space with an integration
    /// attached as `owner` (C10); `params.invalid` for values the active
    /// version does not admit. No message repeats a value.
    pub async fn request_run_with(
        &self,
        space_id: SpaceId,
        user: Option<UserId>,
        request: &RunRequest,
        trigger: RunTrigger,
    ) -> Result<Run> {
        self.enqueue_run_with(space_id, user, trigger, None, request)
            .await?
            .ok_or_else(|| internal("a requested run was not stored"))
    }

    /// The one path by which a run is asked for: by a request, by the
    /// space itself, and by a firing of its schedule. The space's
    /// `concurrency` and the limits apply alike.
    ///
    /// With `firing`, the run is stored by the update that moves the
    /// schedule's mark to the firing (`fire_schedule`); when that finds
    /// the firing dealt with already, nothing is stored and the answer is
    /// `Ok(None)`. Without, the answer is always the stored run.
    pub(crate) async fn enqueue_run(
        &self,
        space_id: SpaceId,
        user: Option<UserId>,
        trigger: RunTrigger,
        firing: Option<&Firing>,
    ) -> Result<Option<Run>> {
        // A firing of a variant's schedule runs that variant (stage 3d).
        let request = RunRequest {
            variant: firing
                .map(|f| f.variant.clone())
                .filter(|variant| !variant.is_empty()),
            ..RunRequest::default()
        };
        self.enqueue_run_with(space_id, user, trigger, firing, &request)
            .await
    }

    /// As [`Self::enqueue_run`], with the values or the variant a request
    /// gave.
    ///
    /// `concurrency` applies to each variant by itself, the default
    /// rendering counting as one (C6); `limits.run_queue` to the space.
    async fn enqueue_run_with(
        &self,
        space_id: SpaceId,
        user: Option<UserId>,
        trigger: RunTrigger,
        firing: Option<&Firing>,
        request: &RunRequest,
    ) -> Result<Option<Run>> {
        let given = &request.params;
        let inner = &self.inner;
        let space = self.space_to_run(space_id).await?;
        // A migration is a step of a deployment, and nobody asks for one.
        if space.kind != SpaceKind::Job || trigger == RunTrigger::Migrate {
            return Err(not_a_job(&space));
        }
        // A version this release cannot read is not run (C13, §7).
        let version = match space.active_version_id {
            Some(id) => inner
                .store
                .version(id)
                .await?
                .filter(|v| v.not_understood.is_none()),
            None => None,
        };
        let Some(version) = version else {
            return Err(Error::new(
                ErrorCode::SpaceNotDeployed,
                format!(
                    "space `{}` has no active version; deploy it first",
                    space.name
                ),
            ));
        };
        self.check_uploaded(&version).await?;
        let job = version
            .plan
            .job()
            .cloned()
            .ok_or_else(|| not_a_job(&space))?;
        let settings = self.job_settings(&space, &version, &job)?;
        let variant = request.variant.clone().unwrap_or_default();
        let values = match &request.variant {
            None => self.values_of(&space, &version, &job, user, given).await?,
            Some(name) => {
                // The owner's rule comes first, as for values alone.
                if !given.is_empty() {
                    self.owner_rule(&space, user).await?;
                }
                variant_values(&space, &version, name, given)?
            }
        };

        // Held for the request's write: requests of this process go to
        // the store one after the other.
        let admitted = inner.jobs.admit.lock().await;
        let mut run = self.new_run(&space, &version, trigger, user);
        run.scheduled_for = firing.map(|f| f.at);
        if !given.is_empty() {
            run.params = Some(object(values.to_json_value()));
            run.params_given = true;
        }
        if !variant.is_empty() {
            // A variant's values are in the settings the owner's approval
            // covers (C10, C23): the run is not marked.
            run.params = Some(object(values.to_json_value()));
            run.variant.clone_from(&variant);
        }
        // The store decides, over the space's unfinished runs and under
        // the lock of its placement row, so that requests at several
        // members cannot both find room for one (stage 5, C84). A firing
        // passes the same gate in its own update (C124(3)).
        let gate = RunGate {
            concurrency: settings.concurrency,
            queue: inner.config.runs.queue,
        };
        // Asked again on the row as it is now: the store takes a run for
        // any space, and the space may have been given away meanwhile.
        self.space_to_run(space_id).await?;
        let answer = match firing {
            None => inner.store.request_run(&run, gate).await?,
            Some(firing) => {
                match inner
                    .store
                    .fire_run(space_id, firing, &run, gate, self.now())
                    .await?
                {
                    Some(answer) => answer,
                    None => return Ok(None),
                }
            }
        };
        match answer {
            Admitted::Yes => {}
            Admitted::AlreadyActive(active, state) => {
                return Err(Error::new(
                    ErrorCode::RunAlreadyActive,
                    format!(
                        "run `{active}` of space `{}` is {}; wait for it, cancel it, or set \
                         `[job] concurrency` to `queue` or `allow`",
                        space.name,
                        state.as_str()
                    ),
                )
                .with_detail(json!({ "run": active.to_string() })));
            }
            Admitted::QueueFull(waiting) => {
                return Err(Error::new(
                    ErrorCode::RunQueueFull,
                    format!(
                        "{waiting} runs of space `{}` wait already, which is the server's \
                         limit (`limits.run_queue`); try again when one has ended",
                        space.name
                    ),
                ));
            }
        }
        let _ = self.track(run.id);
        drop(admitted);
        let mut detail = json!({
            "run": run.id.to_string(),
            "version": run.version_number,
            "trigger": trigger.as_str(),
        });
        if let Some(firing) = firing {
            detail["scheduled_for"] = json!(firing.at);
        }
        if !given.is_empty() {
            // The names given, never the values (C16).
            detail["params"] = json!(given.keys().collect::<Vec<_>>());
        }
        if !variant.is_empty() {
            detail["variant"] = json!(variant);
        }
        self.event("run.queued", space_id, user, None, detail);
        inner.jobs.wake.notify_one();
        Ok(Some(run))
    }

    /// On a space whose runs may act with the owner's account, only the
    /// owner chooses values (C10). Checked first: whoever may not give
    /// values learns nothing else of the space from the refusal.
    async fn owner_rule(&self, space: &Space, user: Option<UserId>) -> Result<()> {
        if !user.is_some_and(|user| space.owner.is_user(user))
            && self
                .inner
                .store
                .attachments(space.id)
                .await?
                .iter()
                .any(|a| a.attached_as == AttachedAs::Owner)
        {
            return Err(Error::new(
                ErrorCode::ParamsOwnerOnly,
                format!(
                    "space `{}` has an integration attached as `owner`: only its owner gives \
                     values for a run",
                    space.name
                ),
            ));
        }
        Ok(())
    }

    /// The complete values of a requested run: the given ones checked
    /// against the version's declarations, the rest at their defaults.
    async fn values_of(
        &self,
        space: &Space,
        version: &Version,
        job: &JobPlan,
        user: Option<UserId>,
        given: &Values,
    ) -> Result<ParamValues> {
        if given.is_empty() {
            return Ok(version.params.defaults());
        }
        self.owner_rule(space, user).await?;
        if job.outputs.is_some() {
            return Err(Error::new(
                ErrorCode::ParamsUseVariant,
                format!(
                    "space `{}` is a document: its runs publish its output, so a run takes \
                     no values of its own; declare a variant for other values",
                    space.name
                ),
            ));
        }
        if version.params.is_empty() {
            return Err(Error::new(
                ErrorCode::ParamsInvalid,
                format!(
                    "space `{}` declares no parameters; declare them in `[params]` of its \
                     project file",
                    space.name
                ),
            ));
        }
        version.params.complete(given)
    }

    pub async fn run(&self, id: RunId) -> Result<Run> {
        self.inner.store.run(id).await?.ok_or_else(|| no_run(id))
    }

    /// Waits until the run is over and returns it.
    pub async fn wait_run(&self, id: RunId) -> Result<Run> {
        loop {
            // Subscribed before the row is read, so that an end between
            // the two is not missed.
            let done = locked(&self.inner.jobs.done)
                .get(&id)
                .map(|done| done.subscribe());
            let run = self.run(id).await?;
            if run.state.is_terminal() {
                return Ok(run);
            }
            match done {
                // Among several members another may carry the run, and
                // its end is then seen in the row alone (C124(6)): a run
                // that no task of this process carries is also read
                // again after a moment.
                Some(mut done)
                    if !self.inner.config.one_member
                        && !locked(&self.inner.jobs.watched).contains(&id) =>
                {
                    tokio::select! {
                        _ = done.wait_for(|done| *done) => {}
                        () = self.inner.clock.sleep(self.inner.config.runs.poll) => {}
                    }
                }
                Some(mut done) => {
                    let _ = done.wait_for(|done| *done).await;
                }
                // Not known here: another moment, another look.
                None => self.inner.clock.sleep(self.inner.config.runs.poll).await,
            }
        }
    }

    /// How many runs this process has in hand now: those a task of it
    /// carries, and those whose unseen test start it is still removing.
    /// A test waits for this to go down before it reads what a start
    /// that was refused left: the start is asked before its answer is
    /// stored.
    #[doc(hidden)]
    pub fn runs_in_hand(&self) -> usize {
        let jobs = &self.inner.jobs;
        let watched = locked(&jobs.watched).clone();
        let clearing = locked(&jobs.clearing);
        watched.len() + clearing.iter().filter(|id| !watched.contains(*id)).count()
    }

    /// Whether a task of this process still works on the run: one that
    /// carries it, or one that removes what its unseen test start left.
    /// The task of a run that is over stores the run's end first, and
    /// then asks the backend once to remove what it holds of the run. A
    /// test waits for this to be false before it changes what the
    /// backend does next, or counts what it was asked.
    #[doc(hidden)]
    pub fn run_in_hand(&self, id: RunId) -> bool {
        let jobs = &self.inner.jobs;
        locked(&jobs.watched).contains(&id) || locked(&jobs.clearing).contains(&id)
    }

    /// Cancels a run. One that waits is cancelled at once. One that is
    /// going is recorded as cancelled first and stopped then; it becomes
    /// `cancelled` when its processes are gone. One whose unit does not
    /// exist yet is stopped by the task that carries it, once it does. A
    /// run that is over is returned as it is.
    pub async fn cancel_run(&self, id: RunId, actor: Option<UserId>) -> Result<Run> {
        let inner = &self.inner;
        for _ in 0..CAS_ATTEMPTS {
            let run = self.run(id).await?;
            match run.state {
                RunState::Queued => {
                    let mut last = run.clone();
                    last.state = RunState::Cancelled;
                    last.reason = Some(ErrorCode::RunCancelled);
                    last.message = Some("the run was cancelled before it started".to_owned());
                    last.updated_at = self.now();
                    last.finished_at = Some(last.updated_at);
                    match inner.store.update_run(&last, RunState::Queued).await {
                        Ok(stored) => {
                            self.event(
                                "run.cancelled",
                                run.space_id,
                                actor,
                                Some(ErrorCode::RunCancelled),
                                json!({ "run": id.to_string() }),
                            );
                            self.run_done(id);
                            self.without_its_version(&stored).await;
                            return Ok(stored);
                        }
                        // It was started, or ended, just now.
                        Err(StoreError::Conflict) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                RunState::Running => {
                    let mut marked = run.clone();
                    marked.reason = Some(ErrorCode::RunCancelled);
                    marked.updated_at = self.now();
                    match inner.store.update_run(&marked, RunState::Running).await {
                        Ok(stored) => {
                            // A Hub that let go of its runs stops none: the
                            // row says cancelled, and the next Hub stops the
                            // unit at its first look (C136(2)).
                            //
                            // Among several members the unit is stopped
                            // by the one that holds the run, whose task
                            // reads the mark at its next look (C124(9)):
                            // the unit is not on this host.
                            if let Some(instance_id) = stored.instance_id.clone()
                                && !inner.jobs.released()
                                && self.of_this_process(&stored.node_id)
                            {
                                let deployer = self.clone();
                                let grace = inner.config.runs.stop_grace;
                                let target = RunRef {
                                    run_id: id,
                                    instance_id,
                                };
                                // The caller is not kept waiting for the
                                // processes to end. Asked again when the
                                // task runs: the Hub may have let go of its
                                // runs since.
                                tokio::spawn(async move {
                                    let inner = &deployer.inner;
                                    if inner.jobs.released() {
                                        return;
                                    }
                                    let _ = inner.backends.stop_run(&target, grace).await;
                                });
                            }
                            return Ok(stored);
                        }
                        Err(StoreError::Conflict) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                _ => return Ok(run),
            }
        }
        Err(StoreError::Conflict.into())
    }

    /// What a job-kind space is doing. `None` for a service. It describes
    /// the default rendering only: the runs and outputs of variants are in
    /// the list of variants (stage 3d).
    pub async fn job_status(&self, space: &Space) -> Result<Option<JobStatus>> {
        if space.kind != SpaceKind::Job {
            return Ok(None);
        }
        let store = &self.inner.store;
        let current_output = store.current_output(space.id, "").await?;
        // The newest run of the default, found among the newest runs of
        // the space a page at a time.
        let mut last_run = None;
        let mut before = None;
        for _ in 0..JOB_STATUS_PAGES {
            let page = store.list_runs(space.id, before, JOB_STATUS_PAGE).await?;
            before = page.last().map(|run| run.id);
            let full = page.len() == JOB_STATUS_PAGE as usize;
            last_run = page.into_iter().find(|run| run.variant.is_empty());
            if last_run.is_some() || !full {
                break;
            }
        }
        let going = store
            .list_unfinished_runs()
            .await?
            .iter()
            .any(|run| run.space_id == space.id && run.variant.is_empty());
        let state = if going {
            SpaceState::Running
        } else if space.active_version_id.is_none() {
            SpaceState::NotDeployed
        } else if current_output.is_some() {
            SpaceState::Ready
        } else {
            SpaceState::NoOutput
        };
        Ok(Some(JobStatus {
            state,
            current_output,
            last_run,
        }))
    }

    /// Removes what the backend holds of a run that is over. A removal
    /// that fails is tried again in the background, each time after twice
    /// as long: the helper refuses while another request works on the
    /// run, and a hand-over can outlast the request that asked for it.
    /// What is still there after the last try is left to
    /// [`Deployer::sweep_runs`].
    async fn remove_run(&self, target: &RunRef) {
        let inner = &self.inner;
        // A Hub that let go of its runs removes none (C136(2)): the sweep
        // of the next Hub removes what a run that is over left.
        if inner.jobs.released() || inner.backends.remove_run(target).await.is_ok() {
            return;
        }
        let (deployer, target) = (self.clone(), target.clone());
        tokio::spawn(async move {
            let inner = &deployer.inner;
            let mut wait = inner.config.runs.remove_backoff;
            for _ in 0..inner.config.runs.remove_retries {
                inner.clock.sleep(wait).await;
                if inner.jobs.released.load(Ordering::SeqCst)
                    || inner.backends.remove_run(&target).await.is_ok()
                {
                    return;
                }
                wait = wait.saturating_mul(2);
            }
        });
    }

    /// Removes the directories of runs that are over or that the database
    /// does not know: what a removal that failed, or a Hub that was
    /// stopped at the wrong moment, left in `runs/`. The backend removes
    /// them, so on `systemd` the helper removes what belongs to a space's
    /// user. At most `sweep_batch` directories are removed in one call,
    /// and the call stops when as many removals have failed.
    ///
    /// Removals that fail do not use up what one call removes, and a call
    /// that stopped early is continued by the next one where it stopped:
    /// directories that cannot be removed, however many, do not keep a
    /// sweep from reaching the others.
    ///
    /// Among several members each node sweeps what is its own (stage 5,
    /// C118(9), C124): the directory of a run that is over is removed by
    /// the member its row names, with the run's unit; once that member is
    /// ended, by the node of its name in the same way, and by any other
    /// node through the directory alone. A directory that no row names
    /// stays unless the helper's file says its unit was started.
    ///
    /// Call it at start, after [`Deployer::resume_runs`], and from time
    /// to time.
    pub async fn sweep_runs(&self) -> Result<SweepReport> {
        let inner = &self.inner;
        let layout = inner.layout.clone();
        let (found, unknown) =
            tokio::task::spawn_blocking(move || openseat_exec::runs::scratch_directories(&layout))
                .await
                .map_err(|e| internal(format!("the sweep of the runs directory failed: {e}")))?
                .map_err(|e| crate::util::io_error("cannot read the runs directory", &e))?;
        let mut report = SweepReport {
            unknown,
            ..SweepReport::default()
        };
        // In the order of ids, beginning after the directory the last
        // sweep stopped at.
        let mut found = found;
        found.sort_unstable();
        if let Some(last) = locked(&inner.jobs.swept_to).take() {
            let behind = found.partition_point(|id| *id <= last);
            found.rotate_left(behind);
        }
        let batch = inner.config.runs.sweep_batch;
        let mut stopped_at = None;
        let mut tried = None;
        // Among several members each sweeps what is its own (stage 5,
        // C118(9), C124): the members are read once for the sweep.
        let me = self.node_id();
        let members = if inner.config.one_member || found.is_empty() {
            None
        } else {
            Some(inner.store.members().await?)
        };
        for id in found {
            // A run this process looks after is removed by its task.
            if locked(&inner.jobs.watched).contains(&id) {
                continue;
            }
            let row = inner.store.run(id).await?;
            if row.as_ref().is_some_and(|row| !row.state.is_terminal()) {
                continue;
            }
            // Whose the directory is, among several members.
            let mut on_this_host = true;
            let mut started = None;
            if let Some(members) = &members {
                match &row {
                    // A run that is over is removed by the member its row
                    // names: only that node can ask its backend for the
                    // unit. One of a member that is ended is removed by
                    // the node of that name with its unit, and by any
                    // other through the directory alone.
                    Some(row) if row.node_id != me => {
                        let mine = members
                            .iter()
                            .find(|(member, _)| member.id.as_str() == me)
                            .map(|(member, _)| member.name.as_str());
                        match members
                            .iter()
                            .find(|(member, _)| member.id.as_str() == row.node_id)
                        {
                            Some((holder, _)) if !holder.state.is_ended() => continue,
                            Some((holder, _)) => on_this_host = Some(holder.name.as_str()) == mine,
                            // A row that names no member that is known:
                            // nobody else can be asked.
                            None => on_this_host = false,
                        }
                    }
                    Some(_) => {}
                    // A directory that no row names is removed only when
                    // the helper's file says that its unit was started:
                    // what cannot be told to be nobody's stays (C119(1)).
                    None => {
                        started = openseat_exec::runs::started_instance(&inner.layout, id);
                        if started.is_none() {
                            continue;
                        }
                    }
                }
            }
            if report.removed.len() >= batch || report.failed.len() >= batch {
                report.postponed += 1;
                stopped_at = stopped_at.or(tried);
                continue;
            }
            tried = Some(id);
            // The instance id names the run's unit. The run's record has
            // it; without a record, the file the helper left has it. A
            // run with neither was never started, and any id will do.
            let instance_id = row
                .and_then(|row| row.instance_id)
                .or(started)
                .or_else(|| openseat_exec::runs::started_instance(&inner.layout, id))
                .unwrap_or_else(InstanceId::new);
            let target = RunRef {
                run_id: id,
                instance_id,
            };
            let unit = if on_this_host {
                inner.backends.remove_left_run(&target).await
            } else {
                Ok(())
            };
            let removed = match unit {
                Ok(()) => openseat_exec::runs::remove_scratch(&inner.layout, id)
                    .map_err(|e| e.to_string()),
                Err(error) => Err(error.message),
            };
            match removed {
                Ok(()) => report.removed.push(id),
                Err(why) => report.failed.push((id, why)),
            }
        }
        *locked(&inner.jobs.swept_to) = stopped_at;
        Ok(report)
    }

    /// Starts the task that starts waiting runs. Call it once, after
    /// [`Deployer::resume_runs`]. Later calls do nothing.
    pub fn start_runner(&self) {
        if self.inner.jobs.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let deployer = self.clone();
        tokio::spawn(async move {
            loop {
                if deployer.inner.jobs.released.load(Ordering::SeqCst) {
                    return;
                }
                deployer.cancel_again().await;
                deployer.schedule().await;
                tokio::select! {
                    () = deployer.inner.jobs.wake.notified() => {}
                    // A retry's time may have come.
                    () = deployer.inner.clock.sleep(Duration::from_secs(1)) => {}
                }
            }
        });
    }

    /// Stops looking after runs, as a Hub that stops does: no waiting run
    /// is started any more and no end is recorded. The runs themselves go
    /// on; the next Hub takes them up with [`Deployer::resume_runs`].
    ///
    /// From then on this process stops and removes no run (C136(2)): not a
    /// run whose start is answered meanwhile, whatever the answer, not one
    /// that is cancelled, and not one whose end it read. A Hub calls this
    /// first when it is asked to stop, before its store closes.
    pub fn release_runs(&self) {
        self.inner.jobs.released.store(true, Ordering::SeqCst);
        self.inner.jobs.wake.notify_one();
    }

    /// From now on this node takes none of the cluster's leases
    /// (`scheduler`, `janitor`, `retention`, `volumes`), and gives up those it
    /// holds, so that another node takes them at once (stage 5, piece
    /// 5.2e1, §7). A lease whose holder is another node is left alone.
    /// What the node started under them goes on to its end.
    pub async fn begin_drain(&self) {
        self.inner
            .draining
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner
            .leases_given_up
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.give_up_leases().await;
    }

    /// Gives up the leases that this draining node holds and has not given
    /// up yet: the drain asks again at each look until it has been done,
    /// since a lease it still holds is renewed by no one but is not free
    /// until it runs out. Whether all are given up.
    pub async fn give_up_leases(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let holder = openseat_store::model::NodeId(self.node_id());
        let mut all = true;
        for (at, name) in [
            crate::scheduler::LEASE,
            crate::janitor::LEASE,
            crate::retention::LEASE,
            crate::volumes::LEASE,
        ]
        .into_iter()
        .enumerate()
        {
            let bit = 1u8 << at;
            if self.inner.leases_given_up.load(SeqCst) & bit != 0 {
                continue;
            }
            match self.inner.store.drop_lease_of(name, &holder).await {
                Ok(_) => {
                    self.inner.leases_given_up.fetch_or(bit, SeqCst);
                }
                Err(e) => {
                    all = false;
                    tracing::warn!("the lease `{name}` was not given up: {e}; asked again");
                }
            }
        }
        all
    }

    /// The runs of deployments and rollbacks that wait for this node and
    /// that no other node takes: a node that drains starts no run, and the
    /// version of such a run is in this process alone (C102, piece 5.2e1).
    /// Each is ended as failed with `node.draining`, and the deployment
    /// that waits for it fails with that code. A run whose version is
    /// stored while another member holds the space is left: that holder
    /// takes it. How many were ended.
    pub async fn fail_waiting_deployments(&self) -> usize {
        let inner = &self.inner;
        let me = self.node_id();
        let Ok(runs) = inner.store.list_unfinished_runs().await else {
            return 0;
        };
        let mut failed = 0;
        for run in runs {
            if run.state != RunState::Queued || !run.trigger.is_a_step() || run.node_id != me {
                continue;
            }
            let taken_elsewhere =
                matches!(
                    inner.store.holder_of(run.space_id).await,
                    Ok(Some(holder)) if holder.as_str() != me.as_str()
                ) && matches!(inner.store.version(run.version_id).await, Ok(Some(_)));
            if taken_elsewhere {
                continue;
            }
            let ending = Ending::failed(
                ErrorCode::NodeDraining,
                openseat_exec::set::DRAINING_MESSAGE,
            );
            match self.record_end(run.id, ending).await {
                Ok(Some(_)) => failed += 1,
                Ok(None) => {}
                Err(e) => tracing::warn!(run = %run.id, "the run was not ended: {e}"),
            }
        }
        failed
    }

    /// At the deadline of a drain: cancels the runs this node is running
    /// and the deployments and builds it drives (stage 5, piece 5.2e1).
    /// A run it left for a newer node ([`Deployer::leaves_run`]) goes on.
    /// How many runs and deployments it asked to stop.
    pub async fn stop_own_work(&self) -> usize {
        let mut stopped = self.cancel_member_work();
        if let Ok(runs) = self.inner.store.list_unfinished_runs().await {
            for run in runs {
                if run.state == openseat_types::api::runs::RunState::Running
                    && self.of_this_process(&run.node_id)
                    && !self.leaves_run(run.id)
                {
                    match self.cancel_run(run.id, None).await {
                        Ok(_) => stopped += 1,
                        Err(e) => tracing::warn!(run = %run.id, "the run was not cancelled: {e}"),
                    }
                }
            }
        }
        stopped
    }

    /// Takes up the runs a Hub before this one left: those that were
    /// going are watched again, wherever they have got to, and those that
    /// wait keep waiting. A run that belonged to a deployment or rollback
    /// is ended, because the deployment was interrupted with its Hub and
    /// nothing would make its version active.
    ///
    /// A run going on a backend the store records as stopped is cancelled
    /// (C59). One going on a backend whose state is not known is watched
    /// and not cancelled: its end is not decided while the state is not
    /// known (C136(4)), and each pass of the scheduler reads the state
    /// again ([`Deployer::cancel_again`]).
    ///
    /// Call it once at start, after [`Deployer::recover`].
    pub async fn resume_runs(&self) -> Result<ResumeReport> {
        let inner = &self.inner;
        let mut report = ResumeReport::default();
        let mut of_deployments = Vec::new();
        // Among several nodes, the runs of another member that is not
        // ended are that member's, and those of an ended member of
        // another name are the janitor's (stage 5, C116(2)): this node
        // cannot see how they ended. The succession has moved the runs of
        // the member this node succeeded to its own id.
        //
        // The runs are read before the members (C129(2)): a member that
        // joins between the two readings is then known when its runs
        // are looked at. And whatever this reading says, the store moves
        // no run from a member that lives.
        let unfinished = inner.store.list_unfinished_runs().await?;
        let earlier = self.earlier_work().await?;
        let me = NodeId(self.node_id());
        for mut run in unfinished {
            if locked(&inner.jobs.watched).contains(&run.id) || !earlier.takes(&run.node_id) {
                continue;
            }
            // A run of a space this release does not run, which a newer
            // member of this node left: neither watched, started nor
            // ended here. Its row and its unit stay for the newer release.
            // While the store does not answer the start fails, as it does
            // when it cannot read the list of runs.
            if self.leave_run(&run, TAKE_BACK_TRIES).await? {
                report.left.push(run.id);
                continue;
            }
            // A run is written by the member its row names and by no
            // other (C83). One that an earlier member of this node left
            // going, and that the succession did not move, is moved now,
            // on the condition that its row still names that member; if
            // it does not, the run is another's and is left alone.
            if run.state == RunState::Running && run.node_id != me.0 {
                let from = NodeId(run.node_id.clone());
                if !inner.store.move_run(run.id, &from, &me).await? {
                    continue;
                }
                match inner.store.run(run.id).await? {
                    Some(moved) => run = moved,
                    None => continue,
                }
            }
            let _ = self.track(run.id);
            let of_deployment =
                run.trigger.is_a_step() && !locked(&inner.jobs.versions).contains_key(&run.id);
            if of_deployment {
                of_deployments.push(run);
                continue;
            }
            match run.state {
                RunState::Running => self.take_up(&run, &mut report).await?,
                _ => report.waiting += 1,
            }
        }
        self.abandon_runs(of_deployments, &mut report).await?;
        inner.jobs.wake.notify_one();
        Ok(report)
    }

    /// Takes back what the earlier member `from` of this node still runs
    /// (C92, C100, C129(1)). Each run that is going and whose row names
    /// `from` is moved to this member, on that condition; a run that was
    /// moved is carried again by a new task, as a run found going at a
    /// start is. A run that cannot be moved, because its row is over or
    /// names another member, is stopped at once, what is left of it is
    /// removed, and its row is not written.
    ///
    /// The tasks that carried runs for `from` in this process stop by
    /// themselves when the process becomes another member
    /// ([`Self::set_member`]); a run is carried again once its earlier
    /// task is gone. Call it after [`Self::set_member`].
    pub async fn take_back_member(&self, from: &str) -> crate::TakeBackReport {
        let inner = &self.inner;
        let mut report = crate::TakeBackReport::default();
        let (earlier, me) = (NodeId(from.to_owned()), NodeId(self.node_id()));
        if earlier == me {
            return report;
        }
        // The runs that tasks of this process carried for that member.
        // Each task stops by itself: it wrote as that member, which is
        // ended (C116(8)).
        let mut carried: HashSet<RunId> = locked(&inner.jobs.carried)
            .iter()
            .filter(|(_, task)| task.holder == from)
            .map(|(id, _)| *id)
            .collect();
        let mut rows = None;
        for attempt in 0..TAKE_BACK_TRIES {
            match inner.store.list_unfinished_runs().await {
                Ok(read) => {
                    rows = Some(read);
                    break;
                }
                Err(e) if attempt + 1 == TAKE_BACK_TRIES => tracing::warn!(
                    "the runs of the member `{from}` could not be read, and none was taken \
                     back: {e}"
                ),
                Err(_) => tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await,
            }
        }
        let Some(rows) = rows else {
            return report;
        };
        let mut resumed = ResumeReport::default();
        let mut tries = TAKE_BACK_TRIES;
        for run in rows {
            if run.state != RunState::Running {
                continue;
            }
            let was_carried = carried.remove(&run.id);
            // Left as it is, as at a start ([`Deployer::resume_runs`]).
            match self.leave_run(&run, tries).await {
                Ok(false) => {}
                Ok(true) => continue,
                // The store did not say, and is asked once for each run
                // after this one. The run of a deployment nothing here
                // waits for would be stopped: it stays as it is. At a
                // start `resume_runs` comes next and looks at it again; a
                // process that rejoins has no such run, since its own
                // start ended them. Every other run is taken back.
                Err(e) => {
                    tracing::warn!("{}", e.message);
                    tries = 1;
                    if run.trigger.is_a_step() {
                        continue;
                    }
                }
            }
            if run.node_id == me.0 {
                // The join already moved it to this member (the
                // succession): the run needs a task of this member.
                if was_carried {
                    self.carry_again(run.clone(), &mut resumed).await;
                    report.kept.push(run.id);
                }
                continue;
            }
            if run.node_id != from {
                if was_carried {
                    self.stop_left(&run).await;
                    report.stopped.push(run.id);
                }
                continue;
            }
            match self.move_to_me(&run, &earlier, &me).await {
                Some(Some(moved)) => {
                    self.carry_again(moved, &mut resumed).await;
                    report.kept.push(run.id);
                }
                // The row no longer names that member or is over: the
                // run is not this node's any more, and is stopped at
                // once (C92). Its row is not written.
                Some(None) => {
                    self.stop_left(&run).await;
                    report.stopped.push(run.id);
                }
                // The store did not say. The run is left as it is: its
                // row still names the earlier member, whose runs are
                // lost after the wait.
                None => {}
            }
        }
        // What a task of this process carried and no row says is going:
        // lost, ended or removed while this node was away.
        for id in carried {
            match inner.store.run(id).await {
                Ok(Some(row)) => {
                    self.stop_left(&row).await;
                    report.stopped.push(id);
                }
                Ok(None) => {
                    self.forget_task(id).await;
                    self.run_done(id);
                }
                Err(e) => tracing::warn!(
                    run = %id,
                    "a run that the member `{from}` carried could not be read, and is left as \
                     it is: {e}"
                ),
            }
        }
        if !resumed.stopped.is_empty() || !resumed.uncancelled.is_empty() {
            tracing::warn!(
                stopped = resumed.stopped.len(),
                uncancelled = resumed.uncancelled.len(),
                "runs taken back from the member `{from}` are on a stopped backend"
            );
        }
        inner.jobs.wake.notify_one();
        report
    }

    /// Takes over, while this Hub runs, a run that an ended member of
    /// another node left going, on a backend whose units outlive their
    /// Hub (pods; stage 6, piece 6.3-A, C34): the run is moved to this
    /// member on the condition that its row still names that member and
    /// that member is ended, and its pod's row passes with it (C75 (5)).
    /// The caller binds what the run needs, then watches it with
    /// [`Deployer::watch_taken`].
    pub async fn take_over_run(&self, run: &Run) -> TakeOver {
        let (from, me) = (NodeId(run.node_id.clone()), NodeId(self.node_id()));
        if from == me || run.state != RunState::Running {
            return TakeOver::No;
        }
        // A run of a space this release does not run is not taken: it goes
        // on, and a node of the newer release takes it.
        if !matches!(self.left_to_newer(run.space_id).await, Ok(false)) {
            return TakeOver::Unknown;
        }
        match self.move_to_me(run, &from, &me).await {
            Some(Some(row)) => TakeOver::Taken(Box::new(row)),
            Some(None) => TakeOver::No,
            None => TakeOver::Unknown,
        }
    }

    /// Watches a run this member took over ([`Deployer::take_over_run`])
    /// as a run taken back is watched: its end is recorded by this member.
    pub async fn watch_taken(&self, run: Run) {
        self.carry_again(run, &mut ResumeReport::default()).await;
        self.inner.jobs.wake.notify_one();
    }

    /// Stops every run that a task of this process carries, and removes
    /// what is left of each, without writing a row (C92, C116(8),
    /// C124(8)): for a Hub whose join was refused after it was declared
    /// gone. It is no member, so it can keep no run and write no end;
    /// what it ran must not go on beside what another member may run
    /// now. The tasks that carried the runs stop by themselves. Returns
    /// the runs that were stopped.
    pub async fn stop_carried_runs(&self) -> Vec<RunId> {
        let inner = &self.inner;
        // From now on every task of a run is one of a member that this
        // process no longer is.
        inner.jobs.generation.fetch_add(1, Ordering::SeqCst);
        let carried: Vec<(RunId, Option<InstanceId>)> = locked(&inner.jobs.carried)
            .iter()
            .map(|(id, task)| (*id, task.instance.clone()))
            .collect();
        let mut stopped = Vec::with_capacity(carried.len());
        for (id, instance) in carried {
            let target = instance.map(|instance_id| RunRef {
                run_id: id,
                instance_id,
            });
            if let Some(target) = &target
                && let Err(e) = inner.backends.stop_run(target, Duration::ZERO).await
            {
                tracing::warn!(
                    run = %id,
                    "a run of a Hub that may not rejoin could not be stopped: {}",
                    e.message
                );
            }
            stopped.push(id);
            let deployer = self.clone();
            tokio::spawn(async move {
                deployer.forget_task(id).await;
                if let Some(target) = target {
                    let _ = deployer.inner.backends.finish_run(&target, false).await;
                    deployer.remove_run(&target).await;
                }
                deployer.run_done(id);
            });
        }
        stopped
    }

    /// Records a run that the ended member `member` left going as
    /// `lost`, for the janitor, once the wait of §4 is over on both
    /// clocks (C95, C118(6)). The end is written on the condition that
    /// the row still names that member and is `running`: a run that was
    /// taken back, or that its node ended meanwhile, is left as it is.
    /// The run may still be going on its node, so it is never started
    /// again by itself (`may_still_run`); the mail of a failed run is
    /// written with the end. Returns whether this call ended the run.
    ///
    /// Call it inside [`openseat_store::under_lease`].
    pub(crate) async fn lose_run(&self, row: &Run, member: &NodeId) -> Result<bool> {
        let mut last = row.clone();
        last.state = RunState::Lost;
        last.reason = Some(ErrorCode::RunLost);
        // A run that has a deadline was stopped by it long before this
        // pass: the wait of §4 is longer than the grace (C79, C101). It is
        // certainly not going, so it is lost as one stopped at its
        // deadline and tried again by the job's `retries`. One without
        // may still be going on its node, and is never started again by
        // itself.
        let stopped = row.has_deadline;
        // No other migration of the space may start beside one that may
        // still be going: its unit is recorded with its end, and not when
        // the end is refused because the node took the run back (EL5).
        let unit = match &row.instance_id {
            Some(instance_id) if row.trigger == RunTrigger::Migrate && !stopped => {
                Some(StrayUnit {
                    run_id: row.id,
                    space_id: row.space_id,
                    instance_id: instance_id.clone(),
                    until: self.unit_ends_by(row, None, false),
                })
            }
            _ => None,
        };
        last.message = Some(if stopped {
            "the node that ran this run stopped answering and was declared gone. The run's \
             deadline came there, so it was stopped, and it is not going any more"
                .to_owned()
        } else {
            "the node that ran this run stopped answering and was declared gone. The run may \
             still be going there, or may have ended with nothing to say how. It was not \
             started again: look at what it changed, then start it again if that is safe"
                .to_owned()
        });
        last.exit_code = None;
        last.updated_at = self.now();
        last.finished_at = Some(last.updated_at);
        let retry = if stopped {
            let retries = self
                .read_context(row)
                .await
                .ok()
                .map(|context| context.settings.retries);
            let ending = Ending {
                detail: Some("deadline"),
                ..Ending::failed(ErrorCode::RunLost, "")
            };
            will_retry(&last, &ending, retries).then(|| self.retry_of(&last))
        } else {
            None
        };
        let notify = self
            .notify_facts(
                last.space_id,
                crate::outbox::mail_kind(last.trigger, last.state).is_some(),
            )
            .await;
        let writes = EndWrites {
            unit,
            mail: if self.mail_on() {
                crate::outbox::mail_kind(last.trigger, last.state)
            } else {
                None
            },
            retry,
            notify,
        };
        // Built before the write so the stored event and the one handed
        // to the sink are the same event (C133(3)).
        let event = Event::new("run.lost", last.updated_at)
            .space(last.space_id)
            .reason(ErrorCode::RunLost)
            .detail(json!({
                "run": last.id.to_string(),
                "version": last.version_number,
                "attempt": last.attempt,
                "exit_code": last.exit_code,
                "message": last.message,
                "detail": if stopped { "deadline" } else { "may_still_run" },
                "node": member.as_str(),
            }));
        let ended = match self
            .inner
            .store
            .end_run_as(&last, &writes, member, Some(&event))
            .await
        {
            Ok(Ended::Yes(ended)) => ended,
            // Taken back or moved meanwhile.
            Ok(Ended::NotMine) => return Ok(false),
            // Changed meanwhile: the next pass reads it again.
            Err(StoreError::Conflict) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let stored = &ended.run;
        if stopped {
            tracing::warn!(
                run = %stored.id,
                member = %member.as_str(),
                "a run of a member that was declared gone was recorded lost at its deadline"
            );
        } else {
            tracing::warn!(
                run = %stored.id,
                member = %member.as_str(),
                "a run of a member that was declared gone was recorded lost; it may still be \
                 going on that node"
            );
        }
        // Already stored with the end. The sink skips an id it has.
        self.inner.events.record(event);
        self.run_done(stored.id);
        self.without_its_version(stored).await;
        if let Some(retry) = &ended.retry {
            let _ = self.track(retry.id);
            self.event(
                "run.queued",
                retry.space_id,
                None,
                None,
                json!({
                    "run": retry.id.to_string(),
                    "retry_of": stored.id.to_string(),
                    "attempt": retry.attempt,
                    "trigger": "retry",
                }),
            );
        }
        self.notify_dropped(stored.space_id, &ended.notify_dropped)
            .await;
        if ended.unwritten > 0 {
            self.outbox_full(stored, ended.unwritten).await;
        }
        self.inner.jobs.wake.notify_one();
        Ok(true)
    }

    /// Ends a waiting run of a deployment or rollback whose member was
    /// ended and cleaned (C124(5)): its version was in that process's
    /// memory alone, so no other node can start it, and its deployment
    /// was failed with the cleaning. Returns whether this call ended it.
    ///
    /// Call it inside [`openseat_store::under_lease`].
    pub(crate) async fn end_stranded_run(&self, row: &Run, member: &NodeId) -> Result<bool> {
        let mut last = row.clone();
        last.state = RunState::Cancelled;
        last.reason = Some(ErrorCode::RunCancelled);
        last.message = Some(
            "the node that ran the deployment this run belonged to was declared gone; deploy \
             again"
                .to_owned(),
        );
        last.updated_at = self.now();
        last.finished_at = Some(last.updated_at);
        let writes = EndWrites {
            unit: None,
            mail: None,
            retry: None,
            notify: None,
        };
        let ended = match self
            .inner
            .store
            .end_run(&last, RunState::Queued, &writes)
            .await
        {
            Ok(ended) => ended,
            Err(StoreError::Conflict) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let stored = &ended.run;
        self.event(
            "run.cancelled",
            stored.space_id,
            None,
            stored.reason,
            json!({
                "run": stored.id.to_string(),
                "version": stored.version_number,
                "attempt": stored.attempt,
                "exit_code": stored.exit_code,
                "message": stored.message,
                "node": member.as_str(),
            }),
        );
        self.run_done(stored.id);
        self.without_its_version(stored).await;
        self.inner.jobs.wake.notify_one();
        Ok(true)
    }

    /// Moves a run that is going from the member `from` to this member
    /// (C83). `Some(Some(row))` with the stored row when it was moved,
    /// `Some(None)` when its row no longer names `from` or is over,
    /// `None` when the store did not say.
    async fn move_to_me(&self, run: &Run, from: &NodeId, me: &NodeId) -> Option<Option<Run>> {
        let store = &self.inner.store;
        for _ in 0..TAKE_BACK_TRIES {
            match store.move_run(run.id, from, me).await {
                Ok(true) => {}
                Ok(false) => {
                    // A move whose answer was lost was made (C41).
                    match store.run(run.id).await {
                        Ok(Some(row)) if row.state == RunState::Running && row.node_id == me.0 => {
                            return Some(Some(row));
                        }
                        // The row still names the earlier member and is
                        // still going: the move was refused, for example
                        // because that member is not ended. Leave the row,
                        // as when the store does not answer (C133(2)).
                        Ok(Some(row))
                            if row.state == RunState::Running && row.node_id == from.as_str() =>
                        {
                            return None;
                        }
                        Ok(_) => return Some(None),
                        Err(_) => {
                            tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await;
                            continue;
                        }
                    }
                }
                Err(_) => {
                    tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await;
                    continue;
                }
            }
            match store.run(run.id).await {
                Ok(Some(row)) if row.state == RunState::Running && row.node_id == me.0 => {
                    return Some(Some(row));
                }
                Ok(_) => return Some(None),
                Err(_) => tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await,
            }
        }
        tracing::warn!(
            run = %run.id,
            "a run of the member `{from}` could not be moved to this member now: the store \
             did not answer"
        );
        None
    }

    /// Waits until the task that carried `id` for an earlier member is
    /// gone, and forgets it.
    async fn forget_task(&self, id: RunId) {
        let jobs = &self.inner.jobs;
        loop {
            let left = jobs.left.notified();
            tokio::pin!(left);
            left.as_mut().enable();
            {
                let mut carried = locked(&jobs.carried);
                let current = jobs.generation.load(Ordering::SeqCst);
                match carried.get(&id) {
                    Some(task) if task.left => {
                        carried.remove(&id);
                        return;
                    }
                    // No task, or one of the member this process is now.
                    Some(task) if task.generation == current => return,
                    None => return,
                    Some(_) => {}
                }
            }
            left.await;
        }
    }

    /// Carries a run again that was taken back for this member: once
    /// the task of the earlier member is gone, a new task watches the
    /// run, as at a start. A run of a deployment or rollback is ended,
    /// as at a start: its deployment was ended with the earlier member.
    async fn carry_again(&self, run: Run, report: &mut ResumeReport) {
        if tokio::time::timeout(TAKE_BACK_WAIT, self.forget_task(run.id))
            .await
            .is_err()
        {
            let deployer = self.clone();
            tokio::spawn(async move {
                deployer.forget_task(run.id).await;
                deployer.carry_now(run, &mut ResumeReport::default()).await;
            });
            return;
        }
        self.carry_now(run, report).await;
    }

    async fn carry_now(&self, run: Run, report: &mut ResumeReport) {
        if run.trigger.is_a_step() {
            let id = run.id;
            if let Err(e) = self.abandon_runs(vec![run.clone()], report).await {
                tracing::warn!(
                    run = %id,
                    "the run of a deployment that ended with its member could not be ended \
                     now; it is watched, and stopped again: {}",
                    e.message
                );
                // Cancelled and watched: the task that carries it stops its
                // unit at each look, and records its end.
                self.watch_again(&run).await;
                if let Err(e) = self.cancel_run(id, None).await {
                    tracing::warn!(run = %id, "the run was not cancelled: {}", e.message);
                }
            }
            return;
        }
        if let Err(e) = self.take_up(&run, report).await {
            // The run is watched all the same: nothing else would end it.
            tracing::warn!(run = %run.id, "{}", e.message);
            self.watch_again(&run).await;
        }
    }

    /// Stops at once a run that this node ran for an earlier member and
    /// cannot keep (C92), and removes what is left of it once the task
    /// that carried it is gone. The run's row is not written: it is
    /// another member's, or over.
    async fn stop_left(&self, run: &Run) {
        let inner = &self.inner;
        tracing::warn!(
            run = %run.id,
            "a run that an earlier member of this node ran is not this node's any more: it is \
             stopped, and its record is left as it is"
        );
        let target = run.instance_id.clone().map(|instance_id| RunRef {
            run_id: run.id,
            instance_id,
        });
        let mut unrecorded = None;
        if let Some(target) = &target {
            if inner
                .backends
                .stop_run(target, Duration::ZERO)
                .await
                .is_err()
            {
                let timeout = self
                    .context(run)
                    .await
                    .ok()
                    .map(|context| context.settings.run_timeout.as_std());
                if !self.stray(run, target, timeout, false).await {
                    unrecorded = Some(self.stray_unit(run, target, timeout, false));
                }
            } else {
                // Recorded when this node was declared gone (see
                // `lose_run`): the next migration need not wait for it.
                let _ = inner.store.delete_stray_unit(run.id).await;
            }
            let _ = inner.backends.finish_run(target, false).await;
        }
        let (deployer, id, trigger) = (self.clone(), run.id, run.trigger);
        tokio::spawn(async move {
            deployer.forget_task(id).await;
            // What is left of it stays until the unit is stopped or counted.
            if let Some(unit) = unrecorded
                && trigger == RunTrigger::Migrate
                && !deployer.hold_unit(&unit, false).await
            {
                return;
            }
            if let Some(target) = target {
                deployer.remove_run(&target).await;
            }
            // Those who wait for the run here read its row again.
            deployer.run_done(id);
        });
    }

    /// Takes up a run that is going and that no task of this process
    /// carries: it is watched again, wherever it has got to.
    ///
    /// A run of a stopped backend is ended as the stop ends it (C59),
    /// as the instances of that backend are at adoption. A state that
    /// cannot be read is an error, and the run is not watched.
    async fn take_up(&self, run: &Run, report: &mut ResumeReport) -> Result<()> {
        let inner = &self.inner;
        // A run of a stopped backend is ended as the stop ends
        // it (C59), as the instances of that backend are at
        // adoption: its cancel may have failed at the stop, or
        // the Hub was down then. A state that cannot be read
        // fails the start, as a run list that cannot be read
        // does: read as "not stopped" it would let the run go
        // on on a stopped backend with nothing to say so.
        let on_backend = self.on_backend(run).await.map_err(|e| {
            Error::new(
                e.code,
                format!(
                    "whether the backend of run `{}` is stopped cannot be read: {}",
                    run.id, e.message
                ),
            )
        })?;
        self.watch_again(run).await;
        report.watched.push(run.id);
        match on_backend {
            OnBackend::Stopped(backend) => {
                self.cancel_on_stopped(run, backend, report).await;
            }
            OnBackend::Unknown(backend) => {
                tracing::warn!(
                    run = %run.id,
                    backend = %backend,
                    "a run is going on a backend whose state is not known; it is \
                     watched, and cancelled only if the backend is found stopped"
                );
                locked(&inner.jobs.unknown).insert(
                    run.id,
                    Uncancelled {
                        space: run.space_id,
                        backend,
                        tries: 0,
                        error: String::new(),
                        at: self.now(),
                    },
                );
                report.unknown.push(run.id);
            }
            OnBackend::Going => {}
        }
        Ok(())
    }

    /// Starts a task that carries a run that is going, counted against
    /// the limits of its backend.
    async fn watch_again(&self, run: &Run) {
        let (backend, memory) = match self.context(run).await {
            Ok(context) => (
                budget_of(&context.version).to_owned(),
                context.settings.memory.as_bytes(),
            ),
            Err(_) => (String::new(), 0),
        };
        let reservation = self.inner.dispatcher.count_run(&backend, memory);
        self.watch(run.clone(), reservation, false);
    }

    /// Ends the runs of deployments that the Hub before this one was
    /// carrying out. Their units are stopped all at once, and the start of
    /// this Hub waits for them [`RESUME_STOP_LIMIT`] at most in all
    /// (C136(5)): a unit that has not stopped by then counts as a unit of
    /// unknown state of its space, as one whose stop failed. Each end is
    /// stored before the run's traces are removed (C128(5)); the removals
    /// go on after the start.
    async fn abandon_runs(&self, runs: Vec<Run>, report: &mut ResumeReport) -> Result<()> {
        let inner = &self.inner;
        let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut asked = 0;
        for run in &runs {
            let Some(instance_id) = run.instance_id.clone() else {
                continue;
            };
            let target = RunRef {
                run_id: run.id,
                instance_id,
            };
            let (backends, sent) = (inner.backends.clone(), sent.clone());
            asked += 1;
            tokio::spawn(async move {
                let stopped = backends.stop_run(&target, Duration::ZERO).await.is_ok();
                let _ = sent.send((target.run_id, stopped));
                let _ = backends.finish_run(&target, false).await;
            });
        }
        drop(sent);
        let mut stopped = HashMap::new();
        let limit = inner.clock.sleep(RESUME_STOP_LIMIT);
        tokio::pin!(limit);
        while stopped.len() < asked {
            tokio::select! {
                answer = received.recv() => match answer {
                    Some((id, ok)) => {
                        stopped.insert(id, ok);
                    }
                    None => break,
                },
                () = &mut limit => {
                    tracing::warn!(
                        "{} of {asked} unit(s) of interrupted deployments did not stop within \
                         {} s; they count as units of unknown state of their spaces",
                        asked - stopped.len(),
                        RESUME_STOP_LIMIT.as_secs()
                    );
                    break;
                }
            }
        }
        for run in runs {
            let target = run.instance_id.clone().map(|instance_id| RunRef {
                run_id: run.id,
                instance_id,
            });
            if let Some(target) = &target
                && stopped.get(&run.id) != Some(&true)
            {
                let timeout = self
                    .context(&run)
                    .await
                    .ok()
                    .map(|context| context.settings.run_timeout.as_std());
                let recorded = self.stray(&run, target, timeout, false).await;
                // Without the record the next migration of the space could
                // start beside this one: the row stays as it is.
                if !recorded && run.trigger == RunTrigger::Migrate {
                    return Err(Error::new(
                        ErrorCode::RunLost,
                        format!(
                            "the unit of the migration `{}` could not be stopped, and that \
                             could not be recorded",
                            run.id
                        ),
                    ));
                }
            }
            // The end is stored before the run's traces are removed
            // (C128(5)): a Hub stopped between the two leaves an ended
            // run, whose traces the sweep removes.
            self.record_end(
                run.id,
                Ending::failed(
                    ErrorCode::RunCancelled,
                    "the Hub stopped while the deployment this run belonged to was in \
                     progress; deploy again",
                ),
            )
            .await?;
            if let Some(target) = target {
                let deployer = self.clone();
                tokio::spawn(async move { deployer.remove_run(&target).await });
            }
            report.abandoned.push(run.id);
        }
        Ok(())
    }

    /// Cancels a run found going on a stopped backend at the start, or
    /// notes it to be cancelled again at each pass of the scheduler.
    async fn cancel_on_stopped(&self, run: &Run, backend: String, report: &mut ResumeReport) {
        match self.cancel_run(run.id, None).await {
            Ok(_) => report.stopped.push(run.id),
            // One run must not keep a Hub from starting: the start goes
            // on, and the cancel is tried again at each pass of the
            // scheduler until it is done.
            Err(e) => {
                tracing::warn!(
                    run = %run.id,
                    backend = %backend,
                    "a run of a stopped backend could not be cancelled; it is tried again: {}",
                    e.message
                );
                locked(&self.inner.jobs.uncancelled).insert(
                    run.id,
                    Uncancelled {
                        space: run.space_id,
                        backend,
                        tries: 1,
                        error: e.for_operator(),
                        at: self.now(),
                    },
                );
                report.uncancelled.push(run.id);
            }
        }
    }

    /// The state of the run's backend, or for a render whose version was
    /// never stored its space's, as the store records it. A run with no
    /// backend recorded is on none, and goes on. An error is the store's.
    async fn on_backend(&self, run: &Run) -> Result<OnBackend> {
        let store = &self.inner.store;
        let on = match store.run_backend(run.id).await? {
            Some(on) => Some(on),
            None => store.space_backend(run.space_id).await?,
        };
        let Some(name) = on else {
            return Ok(OnBackend::Going);
        };
        Ok(match self.inner.backends.state_of(&name).await? {
            BackendState::Stopped => OnBackend::Stopped(name),
            // Nothing starts on it (C129(4)), but what goes on there is
            // not ended for it (C136(4)).
            BackendState::Unknown => OnBackend::Unknown(name),
            _ => OnBackend::Going,
        })
    }

    /// Cancels again each run of a stopped backend whose cancel failed at
    /// the start. A run that is over, or no longer recorded, needs none.
    /// Reads again the state of the backend of each run that was found
    /// going on a backend whose state was not known: a run whose backend
    /// is now stopped is cancelled, and one whose backend is known again,
    /// or that is over, is no longer looked at.
    async fn cancel_again(&self) {
        let ids: Vec<RunId> = locked(&self.inner.jobs.uncancelled)
            .keys()
            .copied()
            .collect();
        for id in ids {
            let outcome = self.cancel_run(id, None).await;
            let mut uncancelled = locked(&self.inner.jobs.uncancelled);
            match outcome {
                Err(e) if e.code != ErrorCode::RequestNotFound => {
                    if let Some(entry) = uncancelled.get_mut(&id) {
                        entry.tries = entry.tries.saturating_add(1);
                        entry.error = e.for_operator();
                        entry.at = self.now();
                    }
                }
                _ => {
                    if uncancelled.remove(&id).is_some() {
                        tracing::info!(run = %id, "a run of a stopped backend was cancelled");
                    }
                }
            }
        }
        let unknown: Vec<RunId> = locked(&self.inner.jobs.unknown).keys().copied().collect();
        for id in unknown {
            let run = match self.inner.store.run(id).await {
                Ok(Some(run)) if !run.state.is_terminal() => run,
                Ok(_) => {
                    locked(&self.inner.jobs.unknown).remove(&id);
                    continue;
                }
                Err(e) => {
                    if let Some(entry) = locked(&self.inner.jobs.unknown).get_mut(&id) {
                        entry.error = Error::from(e).for_operator();
                        entry.at = self.now();
                    }
                    continue;
                }
            };
            match self.on_backend(&run).await {
                Ok(OnBackend::Unknown(_)) => {}
                Ok(OnBackend::Stopped(backend)) => {
                    locked(&self.inner.jobs.unknown).remove(&id);
                    let mut report = ResumeReport::default();
                    self.cancel_on_stopped(&run, backend, &mut report).await;
                }
                Ok(OnBackend::Going) => {
                    locked(&self.inner.jobs.unknown).remove(&id);
                }
                Err(e) => {
                    if let Some(entry) = locked(&self.inner.jobs.unknown).get_mut(&id) {
                        entry.error = e.for_operator();
                        entry.at = self.now();
                    }
                }
            }
        }
    }

    /// Why the waiting run `id` is held, when it is held because its
    /// backend refuses its runtime (C149(4)): the refusal, for those who
    /// are shown the run. `None` for a run that is not so held, and for
    /// one whose backend no longer refuses, whatever else it waits for
    /// (C150(2)). Only a run that a pass of the scheduler reached and
    /// found held has the reason: one behind another run of its variant,
    /// or one a pass did not come to, is shown waiting without it.
    pub fn held_by_refusal(&self, id: RunId) -> Option<String> {
        let (on, why) = locked(&self.inner.jobs.held_on_refusal).get(&id).cloned()?;
        matches!(self.inner.backends.runtime_refusal(&on), Ok(Some(_))).then_some(why)
    }

    /// Why the waiting run `id` is held, when what an earlier start of it
    /// left on its backend cannot be removed yet (C152(3)): the backend's
    /// words, for those who are shown the run. `None` for a run that is
    /// not so held. Known to the Hub that was answered so, and not after
    /// a restart until the run's next start is answered.
    pub fn held_by_earlier_try(&self, id: RunId) -> Option<String> {
        locked(&self.inner.jobs.earlier)
            .get(&id)
            .map(|(_, why)| why.clone())
    }

    /// The runs going on a stopped backend that could not be cancelled
    /// yet, one sentence each, for `admin status`.
    pub fn uncancelled_runs(&self) -> Vec<String> {
        let mut said: Vec<String> = locked(&self.inner.jobs.uncancelled)
            .iter()
            .map(|(id, entry)| {
                format!(
                    "run `{id}` of space `{}` is going on the stopped backend `{}` and could \
                     not be cancelled yet; the Hub tries again every second (tried {} time(s), \
                     last at {}: {})",
                    entry.space,
                    entry.backend,
                    entry.tries,
                    openseat_types::api::Timestamp::from_millis(entry.at),
                    entry.error
                )
            })
            .collect();
        said.extend(locked(&self.inner.jobs.unknown).iter().map(|(id, entry)| {
            let mut sentence = format!(
                "run `{id}` of space `{}` is going on the backend `{}`, whose state is not \
                 known; the Hub watches it, and cancels it only if the backend is found \
                 stopped",
                entry.space, entry.backend
            );
            if !entry.error.is_empty() {
                sentence.push_str(&format!(
                    " (the state could not be read at {}: {})",
                    openseat_types::api::Timestamp::from_millis(entry.at),
                    entry.error
                ));
            }
            sentence
        }));
        said
    }

    /// Among several members a run that was asked for here may be
    /// carried, and ended, by another: its end is then in the row alone
    /// (C124(6)). Those who wait for such a run here are woken once the
    /// row says that it is over, and the run is forgotten.
    async fn forget_runs_over_elsewhere(&self, unfinished: &[Run]) {
        let jobs = &self.inner.jobs;
        let known: Vec<RunId> = {
            let watched = locked(&jobs.watched);
            locked(&jobs.done)
                .keys()
                .filter(|id| !watched.contains(*id))
                .filter(|id| !unfinished.iter().any(|run| run.id == **id))
                .copied()
                .collect()
        };
        for id in known {
            // Read again: a run stored after the list was read is not
            // over, and stays known.
            if matches!(self.inner.store.run(id).await, Ok(Some(row)) if row.state.is_terminal())
                && !locked(&jobs.watched).contains(&id)
            {
                self.run_done(id);
            }
        }
    }

    /// One pass of the scheduler: starts waiting runs while the limits
    /// allow, one space after the other.
    pub(crate) async fn schedule(&self) {
        // No run starts while the Hub may not work (stage 5, C57(3)).
        if !self.may_start() {
            return;
        }
        let inner = &self.inner;
        let _admitted = inner.jobs.admit.lock().await;
        let Ok(unfinished) = inner.store.list_unfinished_runs().await else {
            return;
        };
        if !inner.config.one_member {
            self.forget_runs_over_elsewhere(&unfinished).await;
        }
        let limits = inner.config.runs;
        let now = self.now();
        // The member this pass takes runs as, and the number its tasks
        // carry: read together, so that a task whose run was taken for
        // a member that this process no longer is stops as that
        // member's tasks do.
        let generation = inner.jobs.generation.load(Ordering::SeqCst);
        let me = NodeId(self.node_id());
        // `limits.concurrent_runs` is a limit of each node (stage 5):
        // it counts the runs this process holds, not those of other
        // members, nor those it left for a newer node.
        locked(&inner.jobs.elsewhere).retain(|id| unfinished.iter().any(|run| run.id == *id));
        let mut total = unfinished
            .iter()
            .filter(|run| run.state == RunState::Running && self.of_this_process(&run.node_id))
            .filter(|run| !self.leaves_run(run.id))
            .count();
        let mut going: HashMap<SpaceId, usize> = HashMap::new();
        // Runs going of each variant; `concurrency` applies to each.
        let mut going_of: HashMap<(SpaceId, String), usize> = HashMap::new();
        for run in unfinished.iter().filter(|r| r.state == RunState::Running) {
            *going.entry(run.space_id).or_default() += 1;
            *going_of
                .entry((run.space_id, run.variant.clone()))
                .or_default() += 1;
        }
        // Oldest first within a space; the list is in the order of ids.
        let mut waiting: Vec<Run> = unfinished
            .into_iter()
            .filter(|run| run.state == RunState::Queued)
            .filter(|run| run.not_before.is_none_or(|at| at <= now))
            .collect();
        // The runs of a space this release does not run wait, queued, for
        // a newer node: nothing below looks at them, moves or ends them.
        // But for the run of a deployment of this process, whose version no
        // other node has: it fails, so that the deployment ends and lets
        // the space go.
        {
            // `None` for a space that cannot be read: its runs wait for a
            // later pass.
            let mut left: HashMap<SpaceId, Option<bool>> = HashMap::new();
            for run in &waiting {
                if let Entry::Vacant(unread) = left.entry(run.space_id) {
                    unread.insert(self.left_to_newer(run.space_id).await.ok());
                }
            }
            for run in &waiting {
                if left.get(&run.space_id) != Some(&Some(true))
                    || !locked(&inner.jobs.versions).contains_key(&run.id)
                {
                    continue;
                }
                // The space's own words, unless it changed meanwhile.
                let Err(refused) = self.space_to_run(run.space_id).await else {
                    continue;
                };
                if refused.code != ErrorCode::NodeSpaceElsewhere {
                    continue;
                }
                let ending = Ending::failed(refused.code, refused.message);
                if let Err(e) = self.record_end(run.id, ending).await {
                    tracing::warn!(run = %run.id, "the run was not ended: {}", e.message);
                }
            }
            waiting.retain(|run| left.get(&run.space_id) == Some(&Some(false)));
        }
        // A migration that waits though its deployment is over is ended: its
        // node may be gone, and the store gives it to nobody (EL5).
        {
            let mut over: HashSet<RunId> = HashSet::new();
            for run in waiting.iter().filter(|r| r.trigger == RunTrigger::Migrate) {
                if self.migration_is_over(run).await {
                    over.insert(run.id);
                    if let Err(e) = self.cancel_run(run.id, None).await {
                        tracing::warn!(run = %run.id, "the run was not ended: {}", e.message);
                    }
                }
            }
            waiting.retain(|run| !over.contains(&run.id));
        }
        // The run of a deployment is taken by the node that builds it:
        // its version is in that process's memory alone until it is
        // made active (stage 5, C102, C124(5)). One that another member
        // asked for is that member's to start or to end.
        // Unless the version is stored: while another member holds the
        // space, the builder stores the version, and the holder takes
        // the run (C102).
        {
            let mut stored: HashSet<RunId> = HashSet::new();
            for run in waiting
                .iter()
                .filter(|run| run.trigger.is_a_step() && run.node_id != me.0)
            {
                // Only the holder of the space takes it: another node
                // that finds the version in the database does not (a
                // rollback's target always is there).
                let holder_here = matches!(
                    inner.store.holder_of(run.space_id).await,
                    Ok(Some(holder)) if holder.as_str() == me.0.as_str()
                );
                if holder_here && let Ok(Some(_)) = inner.store.version(run.version_id).await {
                    stored.insert(run.id);
                }
            }
            let versions = locked(&inner.jobs.versions);
            waiting.retain(|run| {
                !run.trigger.is_a_step()
                    || run.node_id == me.0
                    || versions.contains_key(&run.id)
                    || stored.contains(&run.id)
            });
        }
        // A run said held that no longer waits is forgotten, unless it
        // is the test of the refusal now and may wait again (C149(1));
        // and so is every run whose backend no longer refuses (C150(2)).
        {
            let testing = locked(&inner.jobs.testing);
            locked(&inner.jobs.held_on_refusal).retain(|id, (on, _)| {
                (testing.contains_key(id) || waiting.iter().any(|run| run.id == *id))
                    && matches!(inner.backends.runtime_refusal(on), Ok(Some(_)))
            });
            // The turns are kept only while a backend refuses: they
            // order the tests of that refusal, and nothing after it.
            locked(&inner.jobs.last_test)
                .retain(|on, _| matches!(inner.backends.runtime_refusal(on), Ok(Some(_))));
        }
        // A refresh waits while a deployment of its space is under way:
        // the owner's token is withheld meanwhile, and the refresh of the
        // deployment that queued it would render without it. The
        // deployment wakes the runner when it is over.
        if waiting.iter().any(|run| run.trigger == RunTrigger::Refresh) {
            let deploying: HashSet<SpaceId> = match inner.store.list_unfinished_deployments().await
            {
                Ok(deployments) => deployments
                    .iter()
                    .filter(|d| !d.state.is_terminal())
                    .map(|d| d.space_id)
                    .collect(),
                Err(_) => waiting.iter().map(|run| run.space_id).collect(),
            };
            waiting.retain(|run| {
                run.trigger != RunTrigger::Refresh || !deploying.contains(&run.space_id)
            });
        }
        // A space a move holds starts no run but its move's own render
        // (C57): the others wait, and start after the move with the version
        // active then (C114).
        if !waiting.is_empty() {
            let moving = match self.moving_spaces().await {
                Ok(moving) => moving,
                Err(_) => waiting.iter().map(|run| run.space_id).collect(),
            };
            waiting
                .retain(|run| run.trigger == RunTrigger::Deploy || !moving.contains(&run.space_id));
        }
        let mut contexts: HashMap<RunId, Option<Context>> = HashMap::new();
        // The budgets that had no room in this pass. The oldest run that
        // did not fit keeps its turn: no later run on the same budget
        // starts before it, so that small runs cannot starve a large one.
        // Runs on another budget are not held up by it.
        let mut full: HashSet<Budget> = HashSet::new();
        // The backends that refuse their runtime and for which this pass
        // chose the one run that is the test (C149(1)).
        let mut tested: HashSet<String> = HashSet::new();
        // The test of a refusal goes to each waiting space and variant
        // in turn (C150(5), C151(7)). The pass first finds, for each
        // backend that offers a test, every run that could be it, and
        // starts none of them; it then takes the one whose space and
        // variant were the test longest ago, or never.
        // Whether a backend offers a test is read once in a pass: an offer
        // that comes while the pass looks at the runs would be seen by
        // the later runs only, and the turn would go to one of those.
        let mut offered: HashMap<String, bool> = HashMap::new();
        let mut choosing = true;
        let mut candidates: HashMap<String, Vec<(SpaceId, String)>> = HashMap::new();
        let mut picked: HashMap<String, (SpaceId, String)> = HashMap::new();
        loop {
            if total >= usize::try_from(limits.concurrent).unwrap_or(usize::MAX) {
                return;
            }
            // The spaces that wait, starting after the one served last.
            let mut spaces: Vec<SpaceId> = waiting.iter().map(|run| run.space_id).collect();
            spaces.sort();
            spaces.dedup();
            if let Some(last) = *locked(&inner.jobs.turn) {
                let at = spaces.partition_point(|space| *space <= last);
                spaces.rotate_left(at);
            }
            let mut started = false;
            for space in spaces {
                if total >= usize::try_from(limits.concurrent).unwrap_or(usize::MAX) {
                    return;
                }
                // The oldest waiting run of the space that has room: a run
                // of one variant does not hold up another's (C6).
                let mut chosen = None;
                let mut test_of: Option<String> = None;
                let mut held: HashSet<String> = HashSet::new();
                let mut gone = false;
                for at in 0..waiting.len() {
                    let mut run = waiting[at].clone();
                    if run.space_id != space || held.contains(&run.variant) {
                        continue;
                    }
                    // What its test start left is being removed
                    // (C150(1)): it starts after that, and later runs
                    // of its variant wait behind it.
                    if locked(&inner.jobs.clearing).contains(&run.id) {
                        held.insert(run.variant.clone());
                        continue;
                    }
                    // No run fails because of a move (C114, C119): one that
                    // names a version on the backend the space left takes the
                    // version active where the space is now.
                    if !contexts.contains_key(&run.id)
                        && let Some(moved) = self.after_move(&run).await
                    {
                        waiting[at] = moved.clone();
                        run = moved;
                    }
                    let run = &run;
                    let context = match contexts.get(&run.id) {
                        Some(known) => known.clone(),
                        None => {
                            let context = match self.read_context(run).await {
                                Ok(context) => Some(context),
                                // A store that cannot be read says nothing
                                // about the run (C137(8)): it waits, and its
                                // variant behind it, for a later pass.
                                Err(ContextError::Unread(error)) => {
                                    tracing::warn!(
                                        run = %run.id,
                                        "a waiting run's space or version cannot be read; it \
                                         waits for a later pass: {}",
                                        error.message
                                    );
                                    held.insert(run.variant.clone());
                                    continue;
                                }
                                Err(ContextError::Definite(error)) => {
                                    // It can never start: say why and move on.
                                    let reason = if error.code == ErrorCode::RunLost {
                                        ErrorCode::RunLost
                                    } else {
                                        ErrorCode::RunFailed
                                    };
                                    let _ = self
                                        .record_end(run.id, Ending::failed(reason, error.message))
                                        .await;
                                    None
                                }
                            };
                            contexts.insert(run.id, context.clone());
                            context
                        }
                    };
                    let Some(context) = context else {
                        waiting.remove(at);
                        gone = true;
                        break;
                    };
                    let here = going.get(&space).copied().unwrap_or(0);
                    let of_variant = going_of
                        .get(&(space, run.variant.clone()))
                        .copied()
                        .unwrap_or(0);
                    let per_space = usize::try_from(limits.per_space).unwrap_or(usize::MAX);
                    // What this pass read chooses the run; the store
                    // decides again when the run is taken, under the
                    // lock of the space's placement row (C84).
                    let gate = take_gate(run, &context.settings, limits.per_space);
                    let room = gate.per_space.is_none_or(|_| here < per_space)
                        && (gate.concurrency == Concurrency::Allow || of_variant == 0);
                    // A version recorded on no backend (a row of an upgraded
                    // installation that is not assigned yet) starts nowhere:
                    // its run waits, queued, until the version has one. It
                    // is not failed for a record that is missing.
                    if context.version.backend.is_none() {
                        held.insert(run.variant.clone());
                        continue;
                    }
                    // A run waits, queued, while the backend of its
                    // version refuses its runtime, the first attempt as
                    // much as a retry (C146(4), C148(1)). Later runs of
                    // its variant wait behind it. Each run so held is said
                    // once (C148(2)). One run at a time is let through
                    // when the backend's kind offers a start as the test
                    // of the refusal (C149(1)). A render of a deployment
                    // or of a rollback is not held: the kind refuses it,
                    // and its deployment fails at once (C149(4)).
                    let on = budget_of(&context.version);
                    let render = run.trigger.is_a_step();
                    let mut as_test = false;
                    if !render && let Ok(Some(why)) = inner.backends.runtime_refusal(on) {
                        as_test = room
                            && !tested.contains(on)
                            && !locked(&inner.jobs.testing).values().any(|b| b == on)
                            && *offered.entry(on.to_owned()).or_insert_with(|| {
                                inner.backends.runtime_test(on).unwrap_or(false)
                            });
                        // Runs of one variant keep their order: the turn
                        // goes to another variant or another space.
                        if as_test {
                            let key = (space, run.variant.clone());
                            if choosing {
                                let found = candidates.entry(on.to_owned()).or_default();
                                if !found.contains(&key) {
                                    found.push(key);
                                }
                                as_test = false;
                            } else {
                                as_test = picked.get(on) == Some(&key);
                            }
                        }
                        if !as_test {
                            if locked(&inner.jobs.held_on_refusal)
                                .insert(run.id, (on.to_owned(), why.clone()))
                                .is_none()
                            {
                                tracing::warn!(
                                    run = %run.id,
                                    space = %run.space_id,
                                    "a run waits, queued, while its backend refuses its \
                                     runtime; it starts once the refusal has ended: {why}"
                                );
                            }
                            held.insert(run.variant.clone());
                            continue;
                        }
                    }
                    if room {
                        if as_test {
                            test_of = Some(on.to_owned());
                        }
                        chosen = Some((at, context));
                        break;
                    }
                    // Later runs of the variant wait behind this one.
                    held.insert(run.variant.clone());
                }
                if gone {
                    started = true;
                    continue;
                }
                let Some((at, context)) = chosen else {
                    continue;
                };
                let run = waiting[at].clone();
                // A run counts as one instance against the budget of its
                // backend. A full one holds up only the runs counted
                // against it; on one budget, as on a Hub of one backend,
                // the pass ends there as it always did.
                let budget = inner.backends.budget_of(budget_of(&context.version));
                if full.contains(&budget) {
                    continue;
                }
                let Some(reservation) = inner.dispatcher.reserve_run(
                    budget_of(&context.version),
                    context.settings.memory.as_bytes(),
                ) else {
                    full.insert(budget);
                    continue;
                };
                // Read again right before the run is taken: the space may
                // have been given away since the pass began, and the store
                // would take the run all the same.
                if self.space_to_run(space).await.is_err() {
                    waiting.retain(|run| run.space_id != space);
                    started = true;
                    continue;
                }
                // Only a run that is started spends the pass's test.
                if let Some(on) = &test_of {
                    tested.insert(on.clone());
                }
                waiting.remove(at);
                let mut next = run.clone();
                next.state = RunState::Running;
                next.updated_at = self.now();
                next.started_at = Some(next.updated_at);
                next.instance_id = Some(InstanceId::new());
                next.time_limit = Some(millis(context.settings.run_timeout.as_std()));
                let gate = take_gate(&run, &context.settings, limits.per_space);
                // A run is taken with no deadline. The row says that it has
                // one only after a timer was armed for it and the backend
                // answered (C141(1)): the janitor reads the flag as proof
                // that the run was stopped, and starts it again.
                let mut answer = inner.store.take_run(&next, &me, gate, false).await;
                if answer.is_err() {
                    // The take may have been made and its answer lost
                    // (C41). Asked again as it was, the store answers a
                    // take that was made with the stored row (C129(3)):
                    // else the run were going with no task to carry it.
                    answer = inner.store.take_run(&next, &me, gate, false).await;
                }
                let taken = match answer {
                    Ok(Taken::Yes(stored)) => Ok(stored),
                    Ok(Taken::NotQueued) => Err(()),
                    // Another member took a run of the space meanwhile,
                    // or holds the space: its runs wait for a later
                    // pass, the oldest first as ever.
                    Ok(Taken::NoRoom | Taken::HeldBy(_)) => {
                        waiting.retain(|run| run.space_id != space);
                        Err(())
                    }
                    Err(_) => Err(()),
                };
                match taken {
                    Ok(stored) => {
                        if let Some(on) = test_of {
                            tracing::info!(
                                run = %stored.id,
                                backend = %on,
                                "the run is started as the test of its backend's refusal of \
                                 its runtime; the other runs of the backend wait"
                            );
                            inner.jobs.tested_now(&on, space, &stored.variant);
                            locked(&inner.jobs.testing).insert(stored.id, on);
                        }
                        total += 1;
                        *going.entry(space).or_default() += 1;
                        *going_of.entry((space, stored.variant.clone())).or_default() += 1;
                        *locked(&inner.jobs.turn) = Some(space);
                        started = true;
                        // Not again for a run that is only asked once
                        // more to remove what an earlier start of it
                        // left (C152(3)).
                        if !locked(&inner.jobs.earlier).contains_key(&stored.id) {
                            // Which node started a run is in no record:
                            // its log says it.
                            tracing::info!(run = %stored.id, %space, "this node starts a run");
                            self.event(
                                "run.started",
                                space,
                                None,
                                None,
                                json!({ "run": stored.id.to_string(), "attempt": stored.attempt }),
                            );
                        }
                        self.watch_as(stored, reservation, true, generation);
                    }
                    // Cancelled just now, or taken by another member.
                    Err(()) => started = true,
                }
            }
            if !started {
                // Every run that could be a backend's test was found:
                // the one whose turn was longest ago is taken.
                if choosing && !candidates.is_empty() {
                    choosing = false;
                    let last = locked(&inner.jobs.last_test);
                    for (on, found) in candidates.drain() {
                        let turns = last.get(&on);
                        if let Some(key) = found
                            .into_iter()
                            .min_by_key(|key| turns.and_then(|t| t.get(key)).copied().unwrap_or(0))
                        {
                            picked.insert(on, key);
                        }
                    }
                    continue;
                }
                return;
            }
        }
    }

    /// Starts the task that carries one run to its end.
    ///
    /// The task is the work of the member that holds the run: its store
    /// handle is pinned at its spawn (C116(8), C96), and it writes the
    /// run's end, its output's record and its publication as that member
    /// alone, so that a run is never written by a member that its row
    /// does not name (C83). After a rejoin the task commits nothing: it
    /// stops as the task of a Hub that let go of its runs (C124(9)).
    fn watch(&self, run: Run, reservation: RunReservation, fresh: bool) {
        let generation = self.inner.jobs.generation.load(Ordering::SeqCst);
        self.watch_as(run, reservation, fresh, generation);
    }

    /// [`Self::watch`] for a run that was taken while this process's
    /// tasks carried the number `generation`.
    fn watch_as(&self, run: Run, reservation: RunReservation, fresh: bool, generation: u64) {
        locked(&self.inner.jobs.watched).insert(run.id);
        let _ = self.track(run.id);
        let deployer = self.clone();
        let watcher = Watcher {
            holder: run.node_id.clone(),
            generation,
            left: false,
            instance: run.instance_id.clone(),
        };
        locked(&self.inner.jobs.carried).insert(run.id, watcher.clone());
        let generation = watcher.generation;
        tokio::spawn(WATCHER.scope(watcher.clone(), async move {
            let id = run.id;
            let worker = {
                let deployer = deployer.clone();
                tokio::spawn(openseat_store::pin_task(
                    WATCHER.scope(watcher, async move { deployer.carry(run, fresh).await }),
                ))
            };
            let carried = worker.await;
            // The run waits again (C149(1), C149(2)): it is not over, and
            // those who wait for its end go on waiting. Its task gave up
            // the run when it stored that, and touches nothing of it
            // now: a later start of the run may be under way (C150(1)).
            if matches!(carried, Ok(Carried::WaitsAgain)) {
                drop(reservation);
                deployer.inner.jobs.task_gone(id, generation, false);
                deployer.inner.jobs.wake.notify_one();
                return;
            }
            locked(&deployer.inner.jobs.testing).remove(&id);
            if carried.is_err() && !deployer.inner.jobs.released() {
                // The task broke off. The run must still end, or its
                // space could wait for it for ever.
                let _ = deployer
                    .record_end(
                        id,
                        Ending::failed(
                            ErrorCode::RunLost,
                            "the Hub failed while it looked after the run",
                        ),
                    )
                    .await;
            }
            drop(reservation);
            locked(&deployer.inner.jobs.watched).remove(&id);
            // This process became another member while the task carried
            // the run (C124(9)): the run is not over. It is taken back
            // for the new member and carried by a new task, or stopped
            // (C129(1)), and those who wait for its end go on waiting.
            if deployer.inner.jobs.superseded() {
                deployer.inner.jobs.task_gone(id, generation, true);
                return;
            }
            deployer.inner.jobs.task_gone(id, generation, false);
            deployer.run_done(id);
        }));
    }

    /// Whether the run's row says that it was cancelled.
    async fn is_cancelled(&self, id: RunId) -> bool {
        self.run(id)
            .await
            .is_ok_and(|row| row.reason == Some(ErrorCode::RunCancelled))
    }

    /// Whether the deployment that the migration `run` belongs to has left
    /// the state `migrating`. `false` when that cannot be read, and for a
    /// waiting run that no deployment names yet, for a minute.
    async fn migration_is_over(&self, run: &Run) -> bool {
        let store = &self.inner.store;
        let Ok(unfinished) = store.list_unfinished_deployments().await else {
            return false;
        };
        if let Some(of) = unfinished.iter().find(|of| of.run_id == Some(run.id)) {
            return of.state != DeploymentState::Migrating;
        }
        // Only a run whose deployment was `migrating` is ever taken.
        if run.state == RunState::Running {
            return true;
        }
        let Ok(ended) = store.list_deployments(run.space_id, None, 100).await else {
            return false;
        };
        // Read again with its state: it may have named the run just now.
        match ended.iter().find(|of| of.run_id == Some(run.id)) {
            Some(of) => of.state != DeploymentState::Migrating,
            // The deployment names its run right after it is stored. Its
            // node stopped in between, and nobody takes this run.
            None => self.now().saturating_sub(run.created_at) > UNNAMED_IS_OVER,
        }
    }

    /// Why the migration `run` waits: `true` for another migration of its
    /// space that may still be running, `false` for a place.
    async fn migration_waits_for_another(&self, run: &Run) -> bool {
        let store = &self.inner.store;
        let runs = store.list_unfinished_runs_of(run.space_id).await;
        if runs.is_ok_and(|runs| {
            runs.iter()
                .any(|other| other.id != run.id && other.trigger == RunTrigger::Migrate)
        }) {
            return true;
        }
        for unit in store
            .stray_units(run.space_id, self.now())
            .await
            .unwrap_or_default()
        {
            match store.run(unit.run_id).await {
                Ok(Some(of)) if of.trigger != RunTrigger::Migrate => {}
                Ok(_) | Err(_) => return true,
            }
        }
        false
    }

    /// Ends a run that waits, and answers whether it did: `false` for one
    /// that was taken or ended meanwhile.
    async fn end_waiting(&self, run: &Run, why: &str) -> bool {
        let mut last = run.clone();
        last.state = RunState::Cancelled;
        last.reason = Some(ErrorCode::RunCancelled);
        last.message = Some(why.to_owned());
        last.updated_at = self.now();
        last.finished_at = Some(last.updated_at);
        if self
            .inner
            .store
            .update_run(&last, RunState::Queued)
            .await
            .is_err()
        {
            return false;
        }
        self.event(
            "run.cancelled",
            run.space_id,
            None,
            last.reason,
            json!({ "run": run.id.to_string(), "message": why }),
        );
        self.run_done(run.id);
        self.without_its_version(&last).await;
        true
    }

    /// Puts a run back to `queued` whose start its backend's kind refused
    /// because it refuses its runtime, and that left nothing started
    /// (C149(1), C149(2)): the run keeps its attempt, and waits like the
    /// other runs of the backend. `false` when the run was cancelled or
    /// ended meanwhile, or the store did not take the change: the caller
    /// then ends it. With `not_before`, no pass chooses the run before
    /// that time, and the runs behind it do not wait for it.
    async fn wait_again(&self, run: &Run, not_before: Option<Millis>) -> bool {
        let inner = &self.inner;
        for _ in 0..CAS_ATTEMPTS {
            let Ok(row) = self.run(run.id).await else {
                return false;
            };
            if row.state != RunState::Running || row.reason == Some(ErrorCode::RunCancelled) {
                return false;
            }
            let mut back = row;
            back.state = RunState::Queued;
            back.updated_at = self.now();
            back.started_at = None;
            back.instance_id = None;
            back.time_limit = None;
            back.not_before = not_before;
            // Written as the run's holder (C129(4)): a run that was moved
            // or taken back meanwhile is not this task's to put back.
            match inner
                .store
                .update_run_as(&back, RunState::Running, &self.holder())
                .await
            {
                Ok(_) => return true,
                Err(StoreError::Conflict) => {}
                Err(_) => return false,
            }
        }
        false
    }

    /// Gives a run that is `running` and not cancelled a new instance id
    /// in the store, for a second asking of its start (C154(3)). `None`
    /// when it is not such a run any more, or the store did not answer:
    /// the start is then not asked again.
    async fn under_new_instance(&self, run: &Run) -> Option<Run> {
        for _ in 0..CAS_ATTEMPTS {
            let row = self.run(run.id).await.ok()?;
            if row.state != RunState::Running || row.reason == Some(ErrorCode::RunCancelled) {
                return None;
            }
            let mut next = row;
            next.updated_at = self.now();
            next.instance_id = Some(InstanceId::new());
            // As the run's holder (C129(4)).
            match self
                .inner
                .store
                .update_run_as(&next, RunState::Running, &self.holder())
                .await
            {
                Ok(stored) => {
                    if let Some(task) = locked(&self.inner.jobs.carried).get_mut(&stored.id) {
                        task.instance.clone_from(&stored.instance_id);
                    }
                    return Some(stored);
                }
                Err(StoreError::Conflict) => {}
                Err(_) => return None,
            }
        }
        None
    }

    /// [`Self::wait_again`], and this task's giving the run up, in one
    /// step with the scheduler's passes: once the run is `queued` a pass
    /// may start it again, and this task must then hold nothing of it.
    /// `None` when the run does not wait again. With `clearing`, the run
    /// is not chosen until the guard returned is dropped (C150(1),
    /// C151(6)). With `pause`, it is not chosen before that time has
    /// passed either.
    async fn requeue(
        &self,
        run: &Run,
        clearing: bool,
        pause: Option<Duration>,
    ) -> Option<Option<Clearing<'_>>> {
        let jobs = &self.inner.jobs;
        let _admitted = jobs.admit.lock().await;
        let not_before = pause.map(|pause| self.now().saturating_add(millis(pause)));
        if !self.wait_again(run, not_before).await {
            return None;
        }
        let clearing = clearing.then(|| {
            locked(&jobs.clearing).insert(run.id);
            Clearing(jobs, run.id)
        });
        locked(&jobs.testing).remove(&run.id);
        locked(&jobs.watched).remove(&run.id);
        Some(clearing)
    }

    /// Removes what a start of a run that waits again left (C150(1),
    /// C152(1)), in one try and none in the background. The run is not
    /// chosen while this goes on, and other runs are; what a removal
    /// that failed left, or a Hub that stopped here, the kind removes at
    /// the run's next start.
    ///
    /// The removal is not cut off from outside (C152(2)): it runs to the
    /// kind's own limits, each step of it having one. A maintenance
    /// operation that is dropped half-way leaves its tree busy until the
    /// housekeeping, and counts against the backend's limit of
    /// operations left over. It runs in a task of its own, so that the
    /// run's entry goes also when the removal breaks off.
    async fn remove_test_start(&self, run: &Run, target: &RunRef) {
        let inner = &self.inner;
        if inner.jobs.released() {
            return;
        }
        let removal = {
            let (backends, target) = (inner.backends.clone(), target.clone());
            tokio::spawn(async move { backends.remove_run(&target).await })
        };
        let why = match removal.await {
            Ok(Ok(())) => return,
            Ok(Err(left)) => left.message,
            Err(broke) => format!("the removal broke off: {broke}"),
        };
        tracing::warn!(
            run = %run.id,
            "what the run's start left was not removed; its next start removes it first: {why}"
        );
    }

    /// Starts a run, if it is fresh, waits for it to end and records how.
    async fn carry(&self, run: Run, fresh: bool) -> Carried {
        self.carry_inner(run, fresh).await.unwrap_or(Carried::Over)
    }

    /// As [`Deployer::carry`]; `None` where the run is over, or left to
    /// the next Hub.
    async fn carry_inner(&self, mut run: Run, fresh: bool) -> Option<Carried> {
        let inner = &self.inner;
        let Some(instance_id) = run.instance_id.clone() else {
            let _ = self
                .record_end(
                    run.id,
                    Ending::failed(ErrorCode::RunLost, "the run has no unit to look for"),
                )
                .await;
            return None;
        };
        let mut target = RunRef {
            run_id: run.id,
            instance_id,
        };
        // A store that cannot be read says nothing about the run (C137(8)):
        // a run taken up at the start may be going, and is neither stopped
        // nor ended for it. It stays watched, and its space and version are
        // read again at each poll until the store answers.
        let mut said = false;
        let context = loop {
            match self.read_context(&run).await {
                Ok(context) => break Ok(context),
                // A store that closes as the Hub stops is no reason to end
                // the run: the next Hub takes it up (C136(2)).
                Err(_) if inner.jobs.released() => return None,
                Err(ContextError::Unread(error)) => {
                    if !said {
                        said = true;
                        tracing::warn!(
                            run = %run.id,
                            "the space or the version of a run cannot be read; the run is kept \
                             and read again at the next poll: {}",
                            error.message
                        );
                    }
                    inner.clock.sleep(inner.config.runs.poll).await;
                    if inner.jobs.released() {
                        return None;
                    }
                }
                Err(ContextError::Definite(error)) => break Err(error),
            }
        };
        let context = match context {
            Ok(context) => context,
            Err(error) => {
                if inner
                    .backends
                    .stop_run(&target, Duration::ZERO)
                    .await
                    .is_err()
                    && !self.stray_or_hold(&run, &target, None, false).await
                {
                    return None;
                }
                let _ = inner.backends.finish_run(&target, false).await;
                if self
                    .record_end(run.id, Ending::failed(ErrorCode::RunLost, error.message))
                    .await
                    .is_ok()
                {
                    self.remove_run(&target).await;
                }
                return None;
            }
        };
        // A run cancelled before its start is not started.
        if fresh && self.is_cancelled(run.id).await {
            let ending = Ending::failed(
                ErrorCode::RunCancelled,
                "the run was cancelled before its unit was started",
            );
            if self.conclude(&run, &context, ending, None).await {
                self.remove_run(&target).await;
            }
            return None;
        }
        let started = if fresh {
            let mut asked_again = false;
            loop {
                let started = match self.launch(&run, &target, &context).await {
                    // Nothing was asked of the backend.
                    Err(error) => Err((error, true)),
                    // On the backend of the run's version, and nowhere else.
                    Ok(spec) => match backend_of(&context.version) {
                        Err(error) => Err((error, true)),
                        Ok(name) => match self.start_unless_busy(&run, name, spec).await {
                            Ok(()) => Ok(()),
                            Err(error) => {
                                let made_nothing = start_made_nothing(&error);
                                Err((error, made_nothing))
                            }
                        },
                    },
                };
                // A render of a deployment or of a rollback does not wait
                // again as other runs do. One whose start only waited too
                // long for another start's test of the backend's sources
                // of liveness, with no refusal standing, is asked once
                // more before its deployment fails, as a service's
                // candidate is (C153(6)).
                match &started {
                    Err((error, _))
                        if !asked_again
                            && run.trigger.is_a_step()
                            && openseat_exec::error::waited_at_gate(error)
                            && !inner.jobs.released() =>
                    {
                        asked_again = true;
                        // Under a new instance id, as a run that waits
                        // again has: what the first start left, if its
                        // removal was not complete, is then an earlier
                        // try and not an id in use (C154(3)).
                        let Some(again) = self.under_new_instance(&run).await else {
                            break started;
                        };
                        target.instance_id = again.instance_id.clone()?;
                        run = again;
                        tracing::info!(
                            run = %run.id,
                            "the render's start waited too long for another start's test and \
                             was not made; it is asked once more: {}",
                            error.message
                        );
                    }
                    _ => break started,
                }
            }
        } else {
            Ok(())
        };
        if let Err((error, made_nothing)) = started {
            // A Hub that let go of its runs stops, records and removes
            // nothing, whatever the start answered (C136(2)): the run is
            // `running` in the store, and the next Hub takes it up.
            if inner.jobs.released() {
                return None;
            }
            // The run started, and was stopped because its backend was
            // stopped meanwhile (C59): nothing of it runs. Its end is
            // stored, and only then is it removed (C136(1), C128(5)).
            if openseat_exec::error::started_and_stopped(&error) {
                let ending = Ending::failed(
                    error.code,
                    format!("the run could not go on: {}", error.message),
                );
                if self.conclude(&run, &context, ending, None).await {
                    self.remove_run(&target).await;
                }
                return None;
            }
            // The run started, and its backend's kind then refused its
            // runtime and stopped it (C146(4)): it has run, so it is
            // neither lost nor given up. Its end is stored with the
            // refusal's own code, and only then is it removed; it is tried
            // again under the job's retries, which wait while the refusal
            // stands.
            // A refusal of the runtime that stands left nothing started,
            // and the run of a schedule, of the API or of a retry waits
            // for the backend with its attempt unused: one the scheduler
            // chose before it knew of the refusal (C149(2)), and the one
            // let through as the test of the refusal that no source of
            // liveness saw (C149(1)), which is removed first. A render of
            // a deployment or of a rollback ends with the refusal
            // (C149(4)), below.
            let render = run.trigger.is_a_step();
            let test = openseat_exec::error::test_start_refused(&error);
            if test && let Ok(on) = backend_of(&context.version) {
                // Also a test the scheduler did not choose, of sources
                // that were untried (C150(3), (5)).
                inner.jobs.tested_now(on, run.space_id, &run.variant);
            }
            // A run whose space was given away after the run was taken was
            // not started either, and waits for a newer node.
            let elsewhere = made_nothing && error.code == ErrorCode::NodeSpaceElsewhere;
            if !render && (test || elsewhere || openseat_exec::error::refused_for_runtime(&error)) {
                // From here on this task touches nothing of the run but
                // what its own start left, and the run is not started
                // again before that is removed (C150(1)).
                // One whose wait for another start's test ran out is
                // not chosen again at once (C152(4)).
                let pause = openseat_exec::error::waited_at_gate(&error).then_some(GATE_PAUSE);
                if let Some(clearing) = self.requeue(&run, test, pause).await {
                    // It no longer waits for an earlier try's removal.
                    locked(&inner.jobs.earlier).remove(&run.id);
                    tracing::info!(
                        run = %run.id,
                        "the run's start was refused and left nothing started; the run waits \
                         again, with its attempt unused: {}",
                        error.message
                    );
                    if clearing.is_some() {
                        self.remove_test_start(&run, &target).await;
                    }
                    drop(clearing);
                    inner.jobs.wake.notify_one();
                    return Some(Carried::WaitsAgain);
                }
            }
            // What an earlier start of the run left could not be removed:
            // nothing was made. The run waits, queued and shown with the
            // cause, for a time that doubles, and is then started again;
            // it is not lost, and holds no place meanwhile (C151(5),
            // C152(3)).
            if !render && openseat_exec::error::busy_with_earlier_try(&error) {
                let tries = locked(&inner.jobs.earlier)
                    .get(&run.id)
                    .map_or(1, |(tries, _)| tries.saturating_add(1));
                let pause = EARLIER_TRY_PAUSE
                    .saturating_mul(1u32 << (tries - 1).min(8))
                    .min(EARLIER_TRY_WAIT);
                // Said before the run is queued, so that the pass that
                // takes it up again knows it.
                let before =
                    locked(&inner.jobs.earlier).insert(run.id, (tries, error.message.clone()));
                if self.requeue(&run, false, Some(pause)).await.is_some() {
                    tracing::warn!(
                        run = %run.id,
                        "the run waits again, with its attempt unused: its start could not \
                         remove what an earlier start of it left (try {tries}); it is started \
                         again in {} seconds: {}",
                        pause.as_secs(),
                        error.message
                    );
                    return Some(Carried::WaitsAgain);
                }
                // Cancelled or over meanwhile: it ends below.
                let mut earlier = locked(&inner.jobs.earlier);
                match before {
                    Some(before) => earlier.insert(run.id, before),
                    None => earlier.remove(&run.id),
                };
            }
            if openseat_exec::error::started_and_refused(&error) {
                let ending = Ending {
                    retried_on_refusal: true,
                    ..Ending::failed(
                        ErrorCode::BackendRuntimeRefused,
                        format!("the run could not go on: {}", error.message),
                    )
                };
                if self.conclude(&run, &context, ending, None).await {
                    self.remove_run(&target).await;
                }
                return None;
            }
            // The unit may exist though the start reported an error, as
            // when the helper made it but its answer did not arrive in
            // time, and it may appear only after a stop found nothing (M3
            // of the fourth review). Unless the error shows that nothing
            // was made, it is stopped, counted as a unit of unknown state
            // of its space until its time limit has surely ended it, also
            // when a stop finds nothing, and the run is not tried again
            // beside it.
            // A refusal of the set of backends (a backend stopped, not
            // configured, none recorded, or lacking a protection it
            // requires) came before any backend was asked, and a kind's
            // marked refusal before it made anything (C147(1)): nothing
            // was made, and nothing is asked of a backend that is not open.
            let refused = openseat_exec::error::refused_before_start(&error);
            let unknown = !made_nothing && !refused;
            if unknown {
                let _ = inner.backends.stop_run(&target, Duration::ZERO).await;
                let timeout = Some(context.settings.run_timeout.as_std());
                if !self.stray_or_hold(&run, &target, timeout, true).await {
                    return None;
                }
            }
            // What the Hub or the host got wrong is not the bundle's
            // failure. A refusal of the set keeps its own code, such as
            // `backend.stopped`: the run is not lost, it was not started.
            // So does the refusal of an uploaded program: another try would
            // be refused too, so it is not counted as a lost run.
            let uploaded = made_nothing
                && error.code == ErrorCode::PlanToolUnavailable
                && matches!(
                    self.check_uploaded(&context.version).await,
                    Err(e) if e.code == ErrorCode::PlanToolUnavailable
                );
            let reason = match error.code {
                ErrorCode::RunFailed => ErrorCode::RunFailed,
                code if uploaded => code,
                ErrorCode::NodeSpaceElsewhere if made_nothing => ErrorCode::NodeSpaceElsewhere,
                // The version's image has no record (C139(7)): refused
                // before anything was made, with its own code.
                ErrorCode::BackendImageMissing if made_nothing => ErrorCode::BackendImageMissing,
                code if refused => code,
                _ => ErrorCode::RunLost,
            };
            let mut message = format!("the run could not be started: {}", error.message);
            if unknown {
                message.push_str(
                    "; the error does not show that no unit was made, so its unit, if it \
                     exists, counts as a unit of unknown state until its time limit and is \
                     stopped if it appears, and the run is not tried again",
                );
            }
            let ending = Ending {
                given_up: unknown,
                // A kind's refusal before it made anything is a passing
                // state of the host: the run is tried again (C147(1)).
                retried_on_refusal: openseat_exec::error::refused_by_kind_before_start(&error),
                ..Ending::failed(reason, message)
            };
            if self.conclude(&run, &context, ending, None).await && !refused {
                self.remove_run(&target).await;
            }
            return None;
        }

        // The unit ends the run at its time limit; this only looks, and
        // stops a run whose log is over the limit.
        let log = openseat_exec::runs::run_log(&inner.layout, run.id);
        let limit = inner.config.runs.log_limit;
        let mut log_over = false;
        let mut refusals = 0;
        // How many looks in a row found nothing out after the unit's time
        // limit. One such look may be a helper that is busy or restarting.
        let mut unread = 0;
        // The unit is ended by its own time limit, whatever the Hub does.
        // Past that and the grace of a stop, it cannot be going any more.
        let ends_by = run
            .started_at
            .unwrap_or_else(|| self.now())
            .saturating_add(millis(context.settings.run_timeout.as_std()))
            .saturating_add(millis(inner.config.runs.stop_grace))
            .saturating_add(UNIT_END_MARGIN);
        let status = loop {
            match inner.backends.run_status(&target).await {
                Ok(RunStatus::Running) => {
                    refusals = 0;
                    unread = 0;
                }
                Ok(status) => break status,
                // The backend answers that it knows no such run under
                // these ids. An answer that does not change would keep
                // the run going for ever, and its space from running
                // again: after so many in a row the run is given up.
                Err(error) if error.code == ErrorCode::RunLost => {
                    refusals += 1;
                    if refusals >= inner.config.runs.status_refusals {
                        let why = format!(
                            "the backend refused {refusals} times in a row to say how the run \
                             is doing, because it does not know the run under these ids: {}",
                            error.message
                        );
                        self.give_up(&run, &target, &context, why).await;
                        return None;
                    }
                }
                // The backend was reached and could not find out, long
                // after the unit's time limit ended it: what is in the way
                // does not pass, and would keep the space from running
                // again for ever. A run whose backend is not recorded, or
                // not configured, was not asked about at all: it is held,
                // running in the store, until its record or the backend's
                // entry is there (C60), and never given up for a record
                // that is missing.
                Err(error)
                    if error.code != ErrorCode::IsolationProtectionMissing
                        && !on_no_backend(&error)
                        && self.now() >= ends_by =>
                {
                    unread += 1;
                    if unread >= inner.config.runs.status_refusals {
                        let why = format!(
                            "the backend could not say {unread} times in a row how the run \
                             ended, after its time limit had ended it: {}",
                            error.message
                        );
                        self.give_up(&run, &target, &context, why).await;
                        return None;
                    }
                }
                // The backend could not find out, or cannot be asked
                // right now: that is no answer, it neither counts nor
                // clears the count. Ask again; the unit's own time limit
                // ends the run meanwhile.
                Err(_) => {}
            }
            // A Hub that let go of its runs stops none (C136(2)).
            if inner.jobs.released() {
                return None;
            }
            // A migration does not go on without its deployment, whose node
            // may be another one that is gone (EL5).
            if run.trigger == RunTrigger::Migrate
                && !self.is_cancelled(run.id).await
                && self.migration_is_over(&run).await
                && let Err(e) = self.cancel_run(run.id, None).await
            {
                tracing::warn!(run = %run.id, "the run was not cancelled: {}", e.message);
            }
            // A cancellation that arrived before the unit existed found
            // nothing to stop (M3 of the second review): the row says
            // cancelled, so the unit is stopped once it exists, here at the
            // first look after the start and at each look after.
            if self.is_cancelled(run.id).await {
                // Asked again after the read, right before the stop: the
                // read can find a cancel recorded after the Hub let go of
                // its runs, which the next Hub carries out (C136(2)).
                if inner.jobs.released() {
                    return None;
                }
                let _ = inner
                    .backends
                    .stop_run(&target, inner.config.runs.stop_grace)
                    .await;
            }
            if std::fs::metadata(&log).is_ok_and(|meta| meta.len() > limit) {
                log_over = true;
                // The Hub may have let go of its runs while the cancel
                // was read or the unit stopped.
                if inner.jobs.released() {
                    return None;
                }
                // Again at each look until the run is no longer going.
                let _ = inner
                    .backends
                    .stop_run(&target, inner.config.runs.stop_grace)
                    .await;
            }
            inner.clock.sleep(inner.config.runs.poll).await;
            if inner.jobs.released.load(Ordering::SeqCst) {
                return None;
            }
        };
        // A Hub that let go of its runs records and removes nothing: the
        // next Hub reads the same end (C136(2)).
        if inner.jobs.released() {
            return None;
        }
        // Nothing writes to the log any more. A run that ended by itself
        // with a log over the limit keeps its end; its log is cut too.
        cut_log(&log, limit);
        let mut cancelled = self.is_cancelled(run.id).await;
        let succeeded = matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Success,
                ..
            }
        );
        let mut keep = succeeded && !cancelled && !log_over && context.job.outputs.is_some();
        // Of a run found gone, or found with a unit that never started,
        // whether anything of it was started, from the backend's own
        // record of the start; read before `finish_run` and `remove_run`
        // can remove that record. The end is stored before `remove_run`
        // is asked, so a run whose record was removed is never read here
        // as one never asked for.
        let never_started = matches!(status, RunStatus::SetupFailed { .. });
        let asked = if (status == RunStatus::Lost || never_started) && !fresh {
            inner.backends.run_was_started(&target).await.ok().flatten()
        } else {
            None
        };
        // On a backend whose record of a start lasts, a run of which the
        // record says that nothing was started was not started: the Hub
        // that stored it as running stopped before the backend asked its
        // runtime to start the run's unit, whatever was made by then
        // (C151(3), C152(1), C153). Nothing of the run ran. It waits
        // again with its attempt, and what was made for it is removed
        // before it is chosen. The record goes only at `remove_run`,
        // which every path here asks for after the run's end is stored,
        // or after the run was stored as waiting again.
        if asked == Some(false)
            && !cancelled
            && !run.trigger.is_a_step()
            && matches!(inner.backends.start_record_lasts(&target).await, Ok(true))
            && let Some(clearing) = self.requeue(&run, true, None).await
        {
            tracing::info!(
                run = %run.id,
                "a run this Hub took up at its start was never started: its backend has no \
                 unit of it that ran; it waits again, with its attempt unused"
            );
            self.remove_test_start(&run, &target).await;
            drop(clearing);
            inner.jobs.wake.notify_one();
            return Some(Carried::WaitsAgain);
        }
        // What follows reads `asked` of a run found gone only.
        let asked = if never_started { None } else { asked };
        let finished = if keep {
            // A fault of finishing is the Hub's, and is tried again (R3).
            match self.finish_kept(&run, &target, &log).await {
                Kept::Finished(finished) => Ok(finished),
                Kept::Released => return None,
                Kept::Cancelled => {
                    cancelled = true;
                    keep = false;
                    inner.backends.finish_run(&target, false).await
                }
            }
        } else {
            inner.backends.finish_run(&target, false).await
        };
        let (ending, output) = if cancelled {
            (
                Ending {
                    exit_code: exit_code_of(&status),
                    ..Ending::failed(ErrorCode::RunCancelled, "the run was cancelled")
                },
                None,
            )
        } else if log_over {
            (
                Ending {
                    exit_code: exit_code_of(&status),
                    ..Ending::failed(
                        ErrorCode::RunFailed,
                        format!(
                            "the run wrote more than {} to its log and was stopped; write less, \
                             or write to a file in the data directory",
                            openseat_types::units::ByteSize::from_bytes(limit)
                        ),
                    )
                },
                None,
            )
        } else {
            match (&status, finished) {
                // A run this Hub took up is recorded `running` before its
                // backend is asked to start it: the Hub that stopped may
                // never have asked. The backend's own record that it was
                // asked to start the run (the helper's, or the `process`
                // kind's, which a restart of the host removes) says which it
                // is, and the message says no more than it (C128(6)): asked
                // is not started, and no record found is not proof that
                // nothing was asked.
                (RunStatus::Lost, _) if !fresh => {
                    tracing::warn!(
                        run = %run.id,
                        instance = %target.instance_id,
                        started_at = ?run.started_at,
                        time_limit = ?run.time_limit,
                        asked_to_start = ?asked,
                        "a run this Hub took up at its start is gone and left no result"
                    );
                    let message = match asked {
                        Some(false) => {
                            "the run's unit is gone and left no result, and no record of its \
                             start was found: the Hub may have stopped before it asked for the \
                             run, or the host restarted. Run it again"
                        }
                        Some(true) => {
                            "the backend was asked to start the run, and its unit is gone and \
                             left no result; the host may have restarted. Run it again"
                        }
                        None => {
                            "the run's unit is gone and left no result; the host may have \
                             restarted. Run it again"
                        }
                    };
                    (Ending::failed(ErrorCode::RunLost, message), None)
                }
                (_, finished) => {
                    let tree = finished.map(|f| f.output).unwrap_or(OutputTree::None);
                    // A Hub that let go of its runs while the output's
                    // record was refused records nothing: the next Hub
                    // finds the stored tree and records it (C157(2)).
                    self.ending_of(&run, &context, &status, keep, tree).await?
                }
            }
        };
        // The end is stored first, and only then are the run's traces
        // removed (C128(5)). A Hub stopped between the two leaves a run
        // that is over, whose traces the sweep removes
        // ([`Deployer::sweep_runs`]); never a run still `running` whose
        // traces are gone, which the next Hub could only call lost.
        if self.conclude(&run, &context, ending, output).await {
            self.remove_run(&target).await;
        }
        None
    }

    /// Finishes a run whose output is to be kept (R3). An error of the
    /// backend's is a fault of the Hub's side (the kind keeps the run's
    /// tree and answers the same output, or the same refusal, at the next
    /// try; C139(1), (4)): it is tried again, twice as long after each
    /// try, up to [`FINISH_WAIT`]. After [`FINISH_TRIES`] failed tries the
    /// error is said once, in the run's log and the Hub's, naming what the
    /// backend keeps. The run is never recorded lost for it, and its tree
    /// is never removed for it.
    async fn finish_kept(&self, run: &Run, target: &RunRef, log: &std::path::Path) -> Kept {
        let inner = &self.inner;
        let mut tries = 0u32;
        let mut wait = inner.config.runs.poll;
        loop {
            match inner.backends.finish_run(target, true).await {
                Ok(finished) => return Kept::Finished(finished),
                // The Hub may not work (its database's lease, C58(2)): the
                // backend was not asked, the run's tree is kept, and the
                // finish waits until the Hub may work again, or is left to
                // the next holder of the lease. It is no fault of the
                // backend's, and is not counted as a try.
                Err(error) if error.code == ErrorCode::StorageDatabaseUnavailable => {
                    tracing::debug!(
                        run = %run.id,
                        "the run's output is not taken over while this Hub may not work"
                    );
                }
                Err(error) => {
                    tries = tries.saturating_add(1);
                    tracing::warn!(
                        run = %run.id,
                        tries,
                        "the run's output could not be taken over yet: {}",
                        error.message
                    );
                    if tries == FINISH_TRIES {
                        let said = format!(
                            "the run ended and its output could not be taken over after \
                             {tries} tries: {}. The run stays to be finished and is tried again; \
                             cancel it to give its output up",
                            error.message
                        );
                        tracing::error!(run = %run.id, "{said}");
                        say_in_log(log, &said);
                    }
                }
            }
            if inner.jobs.released() {
                return Kept::Released;
            }
            if self.is_cancelled(run.id).await {
                return Kept::Cancelled;
            }
            inner.clock.sleep(wait).await;
            wait = wait.saturating_mul(2).min(FINISH_WAIT);
            if inner.jobs.released() {
                return Kept::Released;
            }
        }
    }

    /// Stores the output of a kept run (C157(2)). An error of the database
    /// that says it cannot be reached says nothing about the output: the
    /// tree stays where it was moved, and the record is asked again, twice
    /// as long after each try, up to [`FINISH_WAIT`], as [`finish_kept`]
    /// asks the backend again. Any other answer is the store's last word.
    /// A Hub that let go of its runs records nothing, and the next Hub's
    /// repeat finds the stored tree; a run cancelled meanwhile gives its
    /// output up, which the sweep of outputs removes.
    ///
    /// [`finish_kept`]: Deployer::finish_kept
    async fn store_kept(
        &self,
        run: &Run,
        accepted: Option<(&std::path::Path, u64, u64)>,
        declared: Option<&str>,
    ) -> Stored {
        let inner = &self.inner;
        let mut wait = inner.config.runs.poll;
        loop {
            match self.store_output(run, accepted, declared).await {
                Err(error) if error.code == ErrorCode::StorageDatabaseUnavailable => {
                    tracing::warn!(
                        run = %run.id,
                        "the record of the run's output could not be stored yet; the output \
                         is kept and its record is asked again: {}",
                        error.message
                    );
                }
                stored => return Stored::Done(stored),
            }
            if inner.jobs.released() {
                return Stored::Released;
            }
            if self.is_cancelled(run.id).await {
                return Stored::Cancelled;
            }
            inner.clock.sleep(wait).await;
            wait = wait.saturating_mul(2).min(FINISH_WAIT);
            if inner.jobs.released() {
                return Stored::Released;
            }
        }
    }

    /// Gives a run its first deadline as soon as its unit is started, and
    /// only then records that it has one (C141(1)). Before the first
    /// heartbeat there is nothing to count from; a backend that does not
    /// stop a run at a deadline, or has not said that it can, has none
    /// to give. In both cases the row says that the run has none, and
    /// the loop gives it one at its next round, if it can then. A failure
    /// is logged.
    async fn arm_first_deadline(&self, run: &Run, name: &str) {
        let inner = &self.inner;
        let (Some(source), true, Some(instance_id)) = (
            inner.deadlines.get(),
            inner.backends.moves_deadline(name),
            run.instance_id.clone(),
        ) else {
            return;
        };
        let Some(deadline) = source.now() else {
            return;
        };
        let target = RunRef {
            run_id: run.id,
            instance_id,
        };
        match inner
            .backends
            .move_run_deadline(name, &target, deadline, source.grace)
            .await
        {
            Ok(openseat_exec::backend::DeadlineSet::Armed) => {}
            // The unit is not going: nothing is armed, and the row must
            // not say that it is (C151(1)). The next round tries again.
            Ok(openseat_exec::backend::DeadlineSet::NotGoing) => return,
            Err(error) => {
                tracing::warn!(
                    run = %run.id,
                    "the first deadline of the run could not be set; the next round sets it: {}",
                    error.message
                );
                return;
            }
        }
        self.record_deadline_of(run.id, &run.node_id).await;
    }

    /// Writes that the run, which `node` holds, has a deadline: a timer
    /// was armed for it. A write that fails is logged; the loop writes it
    /// at its next round.
    pub(crate) async fn record_deadline_of(&self, run: RunId, node: &str) {
        let holder = NodeId(node.to_owned());
        if let Err(error) = self.inner.store.set_run_deadline(run, &holder, true).await {
            tracing::warn!(
                run = %run,
                "the run's deadline was armed but could not be recorded; the next round tries \
                 again: {error}"
            );
        }
    }

    /// Asks the backend `name` to start the run, again while it answers
    /// busy: the helper answers busy before it has made anything for the
    /// run (the space taken by a move, its account locked by another
    /// writer, the run taken by another request), so a busy start made
    /// nothing and is asked again, not recorded as lost (C136(6)). Each
    /// try comes after twice the wait of the one before, up to
    /// [`BUSY_START_WAIT`] between tries and [`BUSY_START_LIMIT`] in all.
    /// A run cancelled meanwhile, or a Hub that let go of its runs, stops
    /// the tries; the last busy answer is then given.
    async fn start_unless_busy(&self, run: &Run, name: &str, spec: RunSpec) -> Result<()> {
        let inner = &self.inner;
        let until = self.now().saturating_add(millis(BUSY_START_LIMIT));
        let mut wait = inner.config.runs.poll;
        loop {
            match inner.backends.start_run_on(name, spec.clone()).await {
                Ok(_) => {
                    locked(&inner.jobs.earlier).remove(&run.id);
                    self.arm_first_deadline(run, name).await;
                    return Ok(());
                }
                Err(error)
                    if matches!(
                        openseat_exec::error::Error::of(&error),
                        Some(openseat_exec::error::Error::Busy(_))
                    ) && self.now() < until =>
                {
                    // What an earlier start left cannot be removed: the
                    // run does not hold its place while it waits for
                    // that; the caller queues it again (C152(3)).
                    if openseat_exec::error::busy_with_earlier_try(&error) {
                        return Err(error);
                    }
                    tracing::info!(
                        run = %run.id,
                        "the backend is busy; the run's start is asked again: {}",
                        error.message
                    );
                    inner.clock.sleep(wait).await;
                    if inner.jobs.released() || self.is_cancelled(run.id).await {
                        return Err(error);
                    }
                    wait = wait.saturating_mul(2).min(BUSY_START_WAIT);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Ends a run the backend keeps saying it does not know, or cannot
    /// say anything about long after its time limit, as lost.
    /// What the backend holds of it is stopped and removed as far as the
    /// backend lets it be; the run's directory is left to
    /// [`Deployer::sweep_runs`] where it does not. The run is not
    /// retried: its unit may still be running, and if the backend would
    /// not stop it either, it runs on untracked until its own time limit,
    /// and its output is never published.
    async fn give_up(&self, run: &Run, target: &RunRef, context: &Context, why: String) {
        let inner = &self.inner;
        // A Hub that let go of its runs stops none (C136(2)).
        if inner.jobs.released() {
            return;
        }
        let stopped = inner
            .backends
            .stop_run(target, inner.config.runs.stop_grace)
            .await;
        let timeout = Some(context.settings.run_timeout.as_std());
        if stopped.is_err() && !self.stray_or_hold(run, target, timeout, false).await {
            return;
        }
        let _ = inner.backends.finish_run(target, false).await;
        let after = match stopped {
            Ok(()) => "it was stopped",
            Err(_) => {
                "it could not be stopped either, so it may still be running until its time \
                 limit; its output is not published"
            }
        };
        let ending = Ending {
            given_up: true,
            ..Ending::failed(
                ErrorCode::RunLost,
                format!("{why}. The run was given up and is not tried again; {after}"),
            )
        };
        if self.conclude(run, context, ending, None).await {
            self.remove_run(target).await;
        }
    }

    /// Records that the unit of a run the Hub stops looking after may
    /// still be running, because it could not be stopped (M2 of the second
    /// review). Its space counts it as a unit of unknown state, which
    /// withholds the owner's token (B13), until a later stop succeeds or
    /// until its own time limit has surely ended it: its start, its time
    /// limit (the one stored with the run when it started, else
    /// `run_timeout`, or the longest one a space may set when neither is
    /// known), the grace of a stop and a margin. The record is in the
    /// database, so it holds across a restart of the Hub.
    ///
    /// With `until_bound`, for a start that failed without showing that
    /// no unit was made, a stop that succeeds does not end the record: the
    /// unit may not exist yet, and a stop then finds nothing. It is
    /// stopped again at each try until the bound.
    ///
    /// Answers whether the record was written.
    async fn stray(
        &self,
        run: &Run,
        target: &RunRef,
        run_timeout: Option<Duration>,
        until_bound: bool,
    ) -> bool {
        let unit = self.stray_unit(run, target, run_timeout, until_bound);
        let until = unit.until;
        let recorded = self.record_stray(&unit).await;
        // Tried again, each time after twice as long: once the unit is
        // stopped it no longer counts.
        let (deployer, target) = (self.clone(), target.clone());
        tokio::spawn(async move {
            let inner = &deployer.inner;
            let mut wait = inner.config.runs.remove_backoff.max(Duration::from_secs(1));
            loop {
                inner.clock.sleep(wait).await;
                if inner.jobs.released.load(Ordering::SeqCst) || deployer.now() >= until {
                    return;
                }
                let stopped = inner
                    .backends
                    .stop_run(&target, inner.config.runs.stop_grace)
                    .await;
                if stopped.is_ok() && !until_bound {
                    let _ = inner.store.delete_stray_unit(target.run_id).await;
                    return;
                }
                wait = wait.saturating_mul(2).min(Duration::from_secs(300));
            }
        });
        recorded
    }

    fn stray_unit(
        &self,
        run: &Run,
        target: &RunRef,
        run_timeout: Option<Duration>,
        until_bound: bool,
    ) -> StrayUnit {
        StrayUnit {
            run_id: run.id,
            space_id: run.space_id,
            instance_id: target.instance_id.clone(),
            until: self.unit_ends_by(run, run_timeout, until_bound),
        }
    }

    /// Records the unit, and answers whether that worked.
    async fn record_stray(&self, unit: &StrayUnit) -> bool {
        for _ in 0..CAS_ATTEMPTS {
            match self.inner.store.put_stray_unit(unit, self.now()).await {
                Ok(()) => return true,
                Err(e) => tracing::warn!(
                    run = %unit.run_id,
                    "a unit that may still run was not recorded: {e}"
                ),
            }
        }
        false
    }

    /// As [`Deployer::stray`]. The next migration of a space starts when
    /// the one before is over and no unit of it is recorded: a migration
    /// whose unit could be neither stopped nor recorded waits here, so that
    /// its run does not end (EL5). `false` when this process no longer looks
    /// after the run: the caller then ends nothing.
    async fn stray_or_hold(
        &self,
        run: &Run,
        target: &RunRef,
        run_timeout: Option<Duration>,
        until_bound: bool,
    ) -> bool {
        if self.stray(run, target, run_timeout, until_bound).await
            || run.trigger != RunTrigger::Migrate
        {
            return true;
        }
        let unit = self.stray_unit(run, target, run_timeout, until_bound);
        self.hold_unit(&unit, until_bound).await
    }

    /// Waits until the unit is stopped, recorded, or has surely ended.
    /// `false` when this process let go of its runs, or is another member.
    async fn hold_unit(&self, unit: &StrayUnit, until_bound: bool) -> bool {
        let inner = &self.inner;
        let target = RunRef {
            run_id: unit.run_id,
            instance_id: unit.instance_id.clone(),
        };
        let mut wait = inner.config.runs.remove_backoff.max(Duration::from_secs(1));
        loop {
            inner.clock.sleep(wait).await;
            if inner.jobs.released() || inner.jobs.superseded() {
                return false;
            }
            if self.now() >= unit.until {
                return true;
            }
            let stopped = inner
                .backends
                .stop_run(&target, inner.config.runs.stop_grace)
                .await;
            if (stopped.is_ok() && !until_bound) || self.record_stray(unit).await {
                return true;
            }
            wait = wait.saturating_mul(2).min(Duration::from_secs(60));
        }
    }

    /// When the unit of a run that nobody looks after has surely ended (see
    /// [`Deployer::stray`]).
    fn unit_ends_by(&self, run: &Run, run_timeout: Option<Duration>, until_bound: bool) -> Millis {
        let inner = &self.inner;
        let timeout = run
            .time_limit
            .map(|limit| Duration::from_millis(u64::try_from(limit).unwrap_or(0)))
            .or(run_timeout)
            .unwrap_or_else(|| inner.config.operator_limits.run_timeout.as_std());
        // A unit whose start failed may be made late, and its own time
        // limit then counts from its own start: the bound counts from now
        // and allows for the helper's call besides.
        let from = match (run.started_at, until_bound) {
            (Some(started), false) => started,
            (started, _) => started
                .unwrap_or(0)
                .max(self.now())
                .saturating_add(LATE_START_MARGIN),
        };
        from.saturating_add(millis(timeout))
            .saturating_add(millis(inner.config.runs.stop_grace))
            .saturating_add(UNIT_END_MARGIN)
    }

    /// The run as it starts after a move of its space (C114, C119): a
    /// queued run, other than a deployment's own, whose version is on
    /// another backend than the space's record names is pointed at the
    /// space's active version there, as every queued run of the space
    /// that names a version elsewhere ([`BackendRepo::move_queued_runs`]),
    /// and read again. `None` when nothing changed: the run is where its
    /// space is, or the space has no active version on its backend.
    ///
    /// [`BackendRepo::move_queued_runs`]: openseat_store::repo::BackendRepo::move_queued_runs
    async fn after_move(&self, run: &Run) -> Option<Run> {
        if matches!(run.trigger, RunTrigger::Deploy | RunTrigger::Migrate)
            || run.state != RunState::Queued
        {
            return None;
        }
        let store = &self.inner.store;
        let space = store.space(run.space_id).await.ok().flatten()?;
        let recorded = space.backend.as_deref()?;
        let version = store.version(run.version_id).await.ok().flatten()?;
        if version.backend.as_deref().is_none_or(|on| on == recorded) {
            return None;
        }
        let active = store
            .version(space.active_version_id?)
            .await
            .ok()
            .flatten()?;
        if active.backend.as_deref() != Some(recorded) {
            return None;
        }
        match store
            .move_queued_runs(space.id, recorded, active.id, active.number, self.now())
            .await
        {
            Ok(0) => None,
            Ok(_) => store.run(run.id).await.ok().flatten(),
            Err(e) => {
                tracing::warn!(run = %run.id, "a run queued before a move could not take the active version: {e}");
                None
            }
        }
    }

    /// Prepares a run's start and returns what to ask the backend for.
    async fn launch(&self, run: &Run, target: &RunRef, context: &Context) -> Result<RunSpec> {
        let inner = &self.inner;
        // Asked here too: the run may have been stored by another node, or
        // before the version was as it is now.
        self.check_uploaded(&context.version).await?;
        // The run may have waited since its context was read: the owner of
        // now decides the variables.
        let space = self.space_to_run(context.space.id).await?;
        // On its version's backend: a move's render runs on the target
        // before the space's record names it (C57). Any other run of a
        // version built elsewhere than the space is now would find no data
        // there; a queued run takes the version active on the space's
        // backend when it is picked (C114, C119), so none should be left.
        let on = backend_of(&context.version)?;
        if run.trigger != RunTrigger::Deploy
            && let Some(recorded) = inner.store.space_backend(context.space.id).await?
            && recorded != on
        {
            return Err(Error::from(openseat_exec::error::Error::Mismatch {
                recorded,
                chosen: on.to_owned(),
            }));
        }
        // On a backend with images, the run's tools are those the record
        // of its version's image lists (C138(4)); a version whose image
        // has no record is refused, naming the image, before anything is
        // made (C139(7)).
        let image_tools = match &context.version.image_id {
            Some(id) => Some(
                inner
                    .store
                    .image(on, id)
                    .await?
                    .map(|row| crate::images::tools_of(&row))
                    .ok_or_else(|| {
                        Error::new(
                            ErrorCode::BackendImageMissing,
                            format!(
                                "version {} runs on the image {id}, which backend `{on}` has \
                                 no record of any more; deploy the bundle again",
                                context.version.number
                            ),
                        )
                    })?,
            ),
            None => None,
        };
        inner
            .backends
            .require_on_for(on, openseat_exec::Work::Runs)?;
        inner
            .backends
            .prepare_space_on(on, context.space.id)
            .await?;
        let env_key = match context.version.environment_id {
            Some(id) => {
                let row = inner.store.environment(id).await?.ok_or_else(|| {
                    Error::new(
                        ErrorCode::RunLost,
                        format!(
                            "version {} has no environment any more; deploy the bundle again",
                            context.version.number
                        ),
                    )
                })?;
                // A kind a newer release wrote is not run from.
                if !row.kind.is_known() {
                    return Err(crate::backends::environment_not_understood(&row.key));
                }
                // The tree the row records (C97).
                Some(self.tree_of(&row).await?)
            }
            None => None,
        };
        // The state the run is made from, for the owner's approval (B13).
        // The space was read before the secrets: if the secrets changed in
        // between, the run holds newer ones than this names, and the state
        // named here can then never be approved again while the run lasts.
        // On the backend that runs it, its version's.
        let state = crate::approval::unit_digest_on(
            &context.space,
            context.version.id,
            context.version.backend.as_deref(),
        );
        // The values stored with the run, read by their structure: they
        // were checked when the run was asked for, and a rule added since
        // must not fail a queued run or its retry. A run that was given no
        // values and renders no variant takes the version's defaults.
        let params = match &run.params {
            Some(stored) if run.params_given || !run.variant.is_empty() => {
                context.version.params.stored(stored)?
            }
            _ => context.version.params.defaults(),
        };
        let service = match (run.trigger, context.version.plan.service()) {
            (RunTrigger::Migrate, Some(plan)) => Some(crate::spec_builder::OfService {
                workdir: plan.launch.workdir.clone(),
            }),
            _ => None,
        };
        let release_tmp = matches!(
            context.job.environment,
            Some(EnvironmentPlan::ElixirMix { .. })
        )
        .then(|| {
            crate::spec_builder::release_tmp_of_run(
                inner.config.kinds.get(on).map_or("", |kind| kind.as_str()),
                &inner.layout,
                &target.instance_id,
            )
        });
        let secrets = self.open_secrets(context.space.id).await?;
        let generated = match &context.job.environment {
            Some(environment) => {
                let given = [&secrets, &context.settings.env, &context.job.run.env];
                self.generated_env(&space, environment, &given).await?
            }
            None => Default::default(),
        };
        let address = self.primary_address(&context.space).await?;
        let galaxy = self.galaxy_of(&space).await?;
        let mut spec = run_spec(
            crate::spec_builder::RunInputs {
                address,
                run_id: run.id,
                instance_id: target.instance_id.clone(),
                space_id: context.space.id,
                space_name: context.space.name.to_string(),
                galaxy,
                content_type: context.space.content_type.clone(),
                version_id: context.version.id,
                version_number: u32::try_from(context.version.number).unwrap_or(u32::MAX),
                job: context.job.clone(),
                settings: context.settings.clone(),
                bundle_path: inner
                    .layout
                    .bundle(context.space.id, context.version.bundle_id),
                env_path: env_key.as_deref().map(|key| inner.layout.environment(key)),
                interpreter_path: context
                    .version
                    .interpreter_path
                    .clone()
                    .map(std::path::PathBuf::from),
                secrets,
                generated,
                params,
                variant: run.variant.clone(),
                image: context.version.image_id.clone(),
                image_tools,
                volumes: self.mounts_of(context.space.id).await?,
                service,
                release_tmp,
            },
            &inner.config,
            &inner.layout,
        )?;
        // A run with values given by anyone but the space's current owner
        // gets no state, so no unit of the space is given the owner's token
        // while it runs (C27). The approved state covers the version, the
        // settings and the secrets, never a run's values, and an
        // integration may have been attached after the run was asked for.
        // So does a variant's run whose values are no longer the variant's
        // in the present settings, which the approval covers (C10).
        let marked = (run.params_given
            && !run
                .requested_by
                .is_some_and(|by| context.space.owner.is_user(by)))
            || !crate::variant_values_hold(&context.space, &context.version.params, run);
        spec.state = (!marked).then_some(state);
        if let Some(id) = context.version.environment_id {
            let _ = inner.store.touch_environment(id, self.now()).await;
        }
        Ok(spec)
    }

    /// How a run that was not cancelled ended, from what the backend
    /// reports, and its output if it has one that can be published.
    /// `None` when the Hub let go of its runs while the output's record
    /// was being stored: nothing is recorded (C157(2)).
    async fn ending_of(
        &self,
        run: &Run,
        context: &Context,
        status: &RunStatus,
        keep: bool,
        tree: OutputTree,
    ) -> Option<(Ending, Option<Output>)> {
        Some(match status {
            RunStatus::Running => unreachable!("a run is ended only when it is not running"),
            RunStatus::Lost => (
                Ending::failed(
                    ErrorCode::RunLost,
                    "the run's unit is gone and left no result; the host may have restarted",
                ),
                None,
            ),
            RunStatus::SetupFailed { message } => (
                Ending::failed(
                    ErrorCode::RunLost,
                    format!("the run's sandbox could not be set up: {message}"),
                ),
                None,
            ),
            // A helper of another release answered an end this Hub does
            // not know (C137(9)): the run is lost, and the word is named.
            RunStatus::EndedUnknown { end, exit_code } => (
                Ending {
                    exit_code: *exit_code,
                    ..Ending::failed(
                        ErrorCode::RunLost,
                        format!(
                            "the backend said that the run ended with `{}`, an end this Hub \
                             does not know; the helper and the Hub may be of different \
                             releases. Run it again",
                            end.chars().take(64).collect::<String>().escape_debug()
                        ),
                    )
                },
                None,
            ),
            RunStatus::Ended { end, exit_code } => {
                let code = *exit_code;
                let with_code = |ending: Ending| Ending {
                    exit_code: code,
                    ..ending
                };
                match end {
                    RunEnd::TimedOut => (
                        with_code(Ending::failed(
                            ErrorCode::RunTimedOut,
                            format!(
                                "the run took longer than {} and was ended (`{}`)",
                                context.settings.run_timeout,
                                if run.trigger == RunTrigger::Migrate {
                                    self.inner.config.runs.migrate_timeout_key
                                } else {
                                    "[job] run_timeout"
                                }
                            ),
                        )),
                        None,
                    ),
                    // The watch of its trees ended it (C140(2)): the
                    // limit's own reason, neither a failure of the content
                    // nor a refusal of its output.
                    RunEnd::TreeLimit => (
                        with_code(Ending::failed(
                            ErrorCode::RunOutputTooLarge,
                            "the run's work copy or output grew past its limits while it ran \
                             and the run was ended (`limits.output_size`, \
                             `limits.output_files`, and the bundle's limits for the work copy); \
                             the run's log names the tree",
                        )),
                        None,
                    ),
                    RunEnd::OomKilled => (
                        with_code(Ending::failed(
                            ErrorCode::RunOomKilled,
                            format!(
                                "the run used more memory than its limit of {} and was ended \
                                 (`[resources] memory`)",
                                context.settings.memory
                            ),
                        )),
                        None,
                    ),
                    RunEnd::Failed => (
                        with_code(Ending::failed(
                            ErrorCode::RunFailed,
                            match code {
                                Some(code) => format!("the run exited with code {code}"),
                                None => "the run was ended by a signal".to_owned(),
                            },
                        )),
                        None,
                    ),
                    // A stop ended the unit, and no one in this Hub asked:
                    // a cancel or a log over the limit is decided before
                    // this (C136(3)). It is not the program's failure. The
                    // signal may come from a stop request or from inside
                    // the unit itself, so the message does not say who sent
                    // it (C137(9)).
                    RunEnd::Stopped => (
                        with_code(Ending::failed(
                            ErrorCode::RunLost,
                            "the run was stopped by a signal, and the Hub did not stop it. Run \
                             it again",
                        )),
                        None,
                    ),
                    // Its moving deadline came and the backend stopped it
                    // (C101): lost, and so retried by the job's `retries`
                    // — the run is certainly not going any more, which a
                    // run that was only given up is not.
                    RunEnd::Deadline => (
                        Ending {
                            detail: Some("deadline"),
                            ..with_code(Ending::failed(
                                ErrorCode::RunLost,
                                "the run was stopped at its deadline: the node had not been \
                                 heard from for the grace of `cluster.run_grace`. It is not \
                                 going any more",
                            ))
                        },
                        None,
                    ),
                    RunEnd::Success if !keep => (
                        Ending {
                            state: RunState::Succeeded,
                            reason: None,
                            message: None,
                            exit_code: code,
                            given_up: false,
                            detail: None,
                            retried_on_refusal: false,
                        },
                        None,
                    ),
                    RunEnd::Success => {
                        let accepted = match &tree {
                            OutputTree::Accepted { path, size, files } => {
                                Some((path.as_path(), *size, *files))
                            }
                            OutputTree::Refused { reason } => {
                                return Some((
                                    with_code(Ending::failed(
                                        ErrorCode::RunOutputRefused,
                                        format!("the run's output was refused: {reason}"),
                                    )),
                                    None,
                                ));
                            }
                            OutputTree::TooLarge { reason } => {
                                return Some((
                                    with_code(Ending::failed(
                                        ErrorCode::RunOutputTooLarge,
                                        format!("the run's output was refused: {reason}"),
                                    )),
                                    None,
                                ));
                            }
                            // Not the run's fault, and not helped by running
                            // it again at once: it is not retried.
                            OutputTree::NoSpace { reason } => {
                                return Some((
                                    with_code(Ending::failed(
                                        ErrorCode::StorageNoSpace,
                                        format!(
                                            "the run's output could not be kept: the disk is \
                                             full: {reason}"
                                        ),
                                    )),
                                    None,
                                ));
                            }
                            OutputTree::None => None,
                        };
                        let declared = context
                            .job
                            .outputs
                            .as_ref()
                            .and_then(|outputs| outputs.index.as_deref());
                        let stored = match self.store_kept(run, accepted, declared).await {
                            Stored::Done(stored) => stored,
                            Stored::Released => return None,
                            Stored::Cancelled => {
                                return Some((
                                    with_code(Ending::failed(
                                        ErrorCode::RunCancelled,
                                        "the run was cancelled",
                                    )),
                                    None,
                                ));
                            }
                        };
                        match stored {
                            Ok(Ok(output)) => (
                                Ending {
                                    state: RunState::Succeeded,
                                    reason: None,
                                    message: None,
                                    exit_code: code,
                                    given_up: false,
                                    detail: None,
                                    retried_on_refusal: false,
                                },
                                Some(output),
                            ),
                            Ok(Err(NotPublishable(reason))) => (
                                with_code(Ending::failed(
                                    REFUSED,
                                    format!("the run's output was refused: {reason}"),
                                )),
                                None,
                            ),
                            Err(error) => (
                                with_code(Ending::failed(
                                    lost_unless_full(&error),
                                    format!(
                                        "the run's output could not be stored: {}",
                                        error.message
                                    ),
                                )),
                                None,
                            ),
                        }
                    }
                }
            }
        })
    }

    /// Stores how a run ended. Returns the stored row, or `None` if the
    /// run was over already.
    async fn record_end(&self, id: RunId, ending: Ending) -> Result<Option<Run>> {
        Ok(self
            .record_end_of(id, ending, false, None)
            .await?
            .map(|ended| ended.run))
    }

    /// As [`Deployer::record_end`]; `published` says whether the run's
    /// output was made what its space serves. A run whose row says it was
    /// cancelled ends `cancelled`, however it ended otherwise, and is never
    /// tried again; only a cancellation that came after its output was
    /// published is too late, and the run keeps its end.
    ///
    /// `retries` is the space's `retries` when the caller tries a failed
    /// run again, `None` when it never does. The update that records the
    /// end also stores the retry, when there is one, or else, when mail is
    /// on and the end causes mail, the run's outbox rows: a crash can never
    /// leave a failed run with neither.
    async fn record_end_of(
        &self,
        id: RunId,
        ending: Ending,
        published: bool,
        retries: Option<u32>,
    ) -> Result<Option<EndedRun>> {
        let inner = &self.inner;
        // The end this process sent whose answer was lost (C41): if the
        // row shows it, the run is over by this process's own write.
        let mut sent: Option<(Run, EndWrites)> = None;
        let mut conflicts = 0;
        while conflicts < CAS_ATTEMPTS {
            let row = match inner.store.run(id).await {
                Ok(Some(row)) => row,
                Ok(None) => return Ok(None),
                // A row that cannot be read ends the loop with the run's
                // failure to be recorded, not a loop for ever (C56(7)).
                Err(e) if e.is_corrupt() => return Err(e.into()),
                // The task of a member that this process no longer is
                // asks in vain for ever: its handle is refused. The run
                // is the new member's to end (C129(1)).
                Err(StoreError::Unavailable(_)) if inner.jobs.superseded() => {
                    return Err(not_this_members(id));
                }
                Err(StoreError::Unavailable(_)) => {
                    tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if row.state.is_terminal() {
                if let Some((sent, writes)) = &sent
                    && is_the_end_sent(&row, sent)
                {
                    self.without_its_version(&row).await;
                    return Ok(Some(self.ended_by_own_write(row, writes).await));
                }
                return Ok(None);
            }
            let ending = if row.reason == Some(ErrorCode::RunCancelled)
                && ending.state != RunState::Cancelled
                && !published
            {
                cancelled_ending(&ending)
            } else {
                ending.clone()
            };
            let mut last = row.clone();
            last.state = ending.state;
            last.reason = ending.reason;
            last.message = ending.message.clone();
            last.exit_code = ending.exit_code;
            last.updated_at = self.now();
            last.finished_at = Some(last.updated_at);
            let notify = self
                .notify_facts(
                    last.space_id,
                    crate::outbox::mail_kind(last.trigger, last.state).is_some(),
                )
                .await;
            let writes = EndWrites {
                unit: None,
                mail: if self.mail_on() {
                    // The store takes the lists of the run's variant, or
                    // for a variant without its own the default's
                    // `on_failure` alone (C24).
                    crate::outbox::mail_kind(last.trigger, last.state)
                } else {
                    None
                },
                retry: will_retry(&last, &ending, retries).then(|| self.retry_of(&last)),
                notify,
            };
            // A run that is going is ended by the member its row names
            // and by no other (C83). A run that waits has no holder.
            let ended = if row.state == RunState::Running {
                match inner
                    .store
                    .end_run_as(&last, &writes, &self.holder(), None)
                    .await
                {
                    Ok(Ended::Yes(ended)) => Ok(ended),
                    Ok(Ended::NotMine) => {
                        tracing::warn!(
                            run = %id,
                            holder = %row.node_id,
                            "the end of a run was not stored: another member holds the run"
                        );
                        return Err(not_this_members(id));
                    }
                    Err(e) => Err(e),
                }
            } else {
                inner.store.end_run(&last, row.state, &writes).await
            };
            match ended {
                Ok(ended) => {
                    let stored = &ended.run;
                    // A lost run has several causes; its message says which.
                    if stored.state == RunState::Lost {
                        tracing::warn!(
                            run = %stored.id,
                            instance = ?stored.instance_id,
                            "a run was recorded lost: {}",
                            stored.message.as_deref().unwrap_or_default()
                        );
                    }
                    let mut detail = json!({
                        "run": stored.id.to_string(),
                        "version": stored.version_number,
                        "attempt": stored.attempt,
                        "exit_code": stored.exit_code,
                        "message": stored.message,
                    });
                    if let Some(cause) = ending.detail {
                        detail["detail"] = json!(cause);
                    }
                    self.event(
                        &format!("run.{}", stored.state.as_str()),
                        stored.space_id,
                        None,
                        stored.reason,
                        detail,
                    );
                    self.run_done(id);
                    self.without_its_version(stored).await;
                    if let Some(retry) = &ended.retry {
                        let _ = self.track(retry.id);
                        self.event(
                            "run.queued",
                            retry.space_id,
                            None,
                            None,
                            json!({
                                "run": retry.id.to_string(),
                                "retry_of": stored.id.to_string(),
                                "attempt": retry.attempt,
                                "trigger": "retry",
                            }),
                        );
                    }
                    self.notify_dropped(stored.space_id, &ended.notify_dropped)
                        .await;
                    if ended.unwritten > 0 {
                        self.outbox_full(stored, ended.unwritten).await;
                    }
                    return Ok(Some(ended));
                }
                Err(StoreError::Conflict) => conflicts += 1,
                // As above: an earlier member's task does not ask again.
                Err(StoreError::Unavailable(_)) if inner.jobs.superseded() => {
                    return Err(not_this_members(id));
                }
                // The outcome is unknown: read the row again in a while,
                // as long as this process runs (C41).
                Err(StoreError::Unavailable(_)) => {
                    sent = Some((last, writes));
                    tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(StoreError::Conflict.into())
    }

    /// A run whose end this process wrote with `writes`, found ended
    /// after the answer to the write was lost: reported, and its waiters
    /// woken, as if the answer had come (C41, C56(7)). The retry the same
    /// write stored is known to the runner and reported. Whether the
    /// space's outbox was full when the end was written is not known any
    /// more: when the end was to cause mail and none of the run's rows is
    /// waiting, that is logged.
    async fn ended_by_own_write(&self, stored: Run, writes: &EndWrites) -> EndedRun {
        self.event(
            &format!("run.{}", stored.state.as_str()),
            stored.space_id,
            None,
            stored.reason,
            json!({
                "run": stored.id.to_string(),
                "version": stored.version_number,
                "attempt": stored.attempt,
                "exit_code": stored.exit_code,
                "message": stored.message,
            }),
        );
        self.run_done(stored.id);
        let mut retry = None;
        if let Some(sent) = &writes.retry
            && let Ok(Some(queued)) = self.inner.store.run(sent.id).await
        {
            let _ = self.track(queued.id);
            self.event(
                "run.queued",
                queued.space_id,
                None,
                None,
                json!({
                    "run": queued.id.to_string(),
                    "retry_of": stored.id.to_string(),
                    "attempt": queued.attempt,
                    "trigger": "retry",
                }),
            );
            retry = Some(queued);
        }
        if writes.mail.is_some()
            && let Ok(rows) = self.inner.store.mail_of_run(stored.id).await
            && rows.is_empty()
        {
            tracing::warn!(
                run = %stored.id,
                "the answer to the run's end was lost: whether its mail was written or the \
                 space's outbox was full is not known"
            );
        }
        EndedRun {
            run: stored,
            retry,
            unwritten: 0,
            notify_dropped: Vec::new(),
        }
    }

    /// The run that tries `last` again: 30 seconds after its end, then
    /// twice as long each time. It is a copy of `last`: its version, its
    /// requester, its values and whether they were given, so a run whose
    /// values withheld the owner's token withholds it again (C27).
    fn retry_of(&self, last: &Run) -> Run {
        let doublings = u32::try_from(last.attempt - 1).unwrap_or(0).min(20);
        let wait = self
            .inner
            .config
            .runs
            .retry_backoff
            .saturating_mul(1u32 << doublings);
        let now = self.now();
        Run {
            id: RunId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            trigger: RunTrigger::Retry,
            retry_of: Some(last.id),
            attempt: last.attempt + 1,
            state: RunState::Queued,
            not_before: Some(
                now.saturating_add(Millis::try_from(wait.as_millis()).unwrap_or(Millis::MAX)),
            ),
            exit_code: None,
            reason: None,
            message: None,
            started_at: None,
            finished_at: None,
            instance_id: None,
            time_limit: None,
            // A retry is a run of its own, not the firing's.
            scheduled_for: None,
            has_deadline: false,
            ..last.clone()
        }
    }

    /// The end of a run that this process carried: published if it may
    /// be, stored, retried if it should be, and what is beyond the
    /// space's retention deleted. `true` when the run is over in the store,
    /// by this end or an earlier one: only then may its traces go.
    async fn conclude(
        &self,
        run: &Run,
        context: &Context,
        mut ending: Ending,
        output: Option<Output>,
    ) -> bool {
        let mut published = false;
        if let Some(output) = &output
            && match run.trigger {
                RunTrigger::Api
                | RunTrigger::Retry
                | RunTrigger::SelfAccess
                | RunTrigger::Schedule
                | RunTrigger::Refresh => true,
                // A deployment's render is published by the deployment;
                // `Unknown` is never stored.
                RunTrigger::Deploy
                | RunTrigger::Rollback
                | RunTrigger::Migrate
                | RunTrigger::Unknown => false,
            }
        {
            // The store does not publish the output of a run whose row says
            // cancelled; `record_end_of` then ends it cancelled.
            match self.publish(output).await {
                Ok(true) => published = true,
                Ok(false) => {
                    ending.message = Some(if run.variant.is_empty() {
                        "the run succeeded, but its output was not published: a newer \
                         version is active, or a later run has published already"
                            .to_owned()
                    } else {
                        "the run succeeded, but its output was not published: a newer \
                         version is active, a later run has published already, or the \
                         variant's values changed or it was removed"
                            .to_owned()
                    });
                }
                Err(error) => {
                    ending = Ending {
                        exit_code: ending.exit_code,
                        ..Ending::failed(
                            lost_unless_full(&error),
                            format!("the run's output could not be published: {}", error.message),
                        )
                    };
                }
            }
        }
        let retries = Some(context.settings.retries);
        let stored = match self.record_end_of(run.id, ending, published, retries).await {
            Ok(Some(ended)) => ended.run,
            // Over already, or no longer there.
            Ok(None) => return true,
            Err(e) => {
                tracing::warn!(
                    run = %run.id,
                    "the end of a run could not be stored; its traces are kept for the next \
                     look: {}",
                    e.message
                );
                return false;
            }
        };
        let _ = self
            .prune_job(
                stored.space_id,
                context.settings.outputs_kept,
                context.settings.runs_kept,
                self.now(),
            )
            .await;
        true
    }

    /// Runs a version for a deployment or a rollback and waits for it:
    /// the run of the start phase. The run's output is written to the
    /// deployment's log as it appears. The output is stored but not
    /// current; the caller makes it current together with the version.
    ///
    /// Errors: the run's own reason if it did not succeed, and
    /// `deploy.cancelled` if the deployment was cancelled meanwhile.
    pub(crate) async fn run_for(
        &self,
        space: &Space,
        version: &Version,
        trigger: RunTrigger,
        user: UserId,
        of: Option<RenderOf<'_>>,
    ) -> Result<(Run, Option<Output>)> {
        let (log, cancel, deployment) = match of {
            Some(of) => (Some(of.log), Some(of.cancel), Some(of.deployment)),
            None => (None, None, None),
        };
        let inner = &self.inner;
        let run = self.new_run(space, version, trigger, Some(user));
        locked(&inner.jobs.versions).insert(run.id, version.clone());
        // The holder of the space takes the run, and reads the version
        // from the database: while another member holds the space, the
        // version is stored before its run is queued, and removed again
        // if the deployment does not succeed (C102, C124(6)). It has no
        // `definition_version` yet (see `has_migrated`).
        let me = self.node_id();
        let held_elsewhere = matches!(
            inner.store.holder_of(space.id).await,
            Ok(Some(holder)) if holder.as_str() != me.as_str()
        );
        let stored_early = held_elsewhere && inner.store.insert_version(version).await.is_ok();
        // Subscribed before the run can start, so that its end is seen.
        let mut done = self.track(run.id);
        // Read again right before the run is stored, which the store does
        // for any space.
        let queued = match self.space_to_run(space.id).await {
            Ok(_) => inner.store.insert_run(&run).await.map_err(Error::from),
            Err(elsewhere) => Err(elsewhere),
        };
        if let Err(error) = queued {
            self.run_done(run.id);
            if stored_early {
                self.remove_early(space.id, version.id, deployment).await;
            }
            locked(&inner.jobs.versions).remove(&run.id);
            return Err(error);
        }
        if let Some(deployment) = deployment {
            // Recorded now, so that a render that fails can be found
            // from its deployment.
            let named = inner.store.set_deployment_run(deployment, run.id).await;
            // Nobody takes a migration that its deployment does not name.
            if trigger == RunTrigger::Migrate
                && let Err(error) = named
            {
                self.end_waiting(&run, "the deployment of the run could not be recorded")
                    .await;
                locked(&inner.jobs.versions).remove(&run.id);
                if stored_early {
                    self.remove_early(space.id, version.id, Some(deployment))
                        .await;
                }
                return Err(error.into());
            }
        }
        self.event(
            "run.queued",
            space.id,
            Some(user),
            None,
            json!({
                "run": run.id.to_string(),
                "version": run.version_number,
                "trigger": trigger.as_str(),
            }),
        );
        inner.jobs.wake.notify_one();
        if let Some(log) = log {
            log.hub(&match trigger {
                RunTrigger::Migrate => {
                    format!("run {} is the migration of the new version", run.id)
                }
                _ => format!("run {} renders the new version", run.id),
            });
        }

        let mut cancel = cancel.cloned();
        let mut cancelled = false;
        let asked_at = self.now();
        // What the log says of the wait of a migration.
        let mut waits_for: Option<bool> = None;
        let mut gave_up: Option<String> = None;
        let mut pump = LogPump::new(openseat_exec::runs::run_log(&inner.layout, run.id));
        loop {
            let ended = async {
                let _ = done.wait_for(|done| *done).await;
            };
            let asked = async {
                match &mut cancel {
                    Some(cancel) if !cancelled => {
                        let _ = cancel.wait_for(|cancelled| *cancelled).await;
                    }
                    _ => std::future::pending().await,
                }
            };
            tokio::select! {
                () = ended => break,
                () = asked => {
                    cancelled = true;
                    let _ = self.cancel_run(run.id, Some(user)).await;
                }
                () = inner.clock.sleep(Duration::from_millis(300)) => {
                    if let Some(log) = log {
                        pump.pump(log);
                    }
                    // Another member that holds the space carries the
                    // run: its end is in the row (C102).
                    // The row is read whoever may take the run: one that
                    // another member took is not ours to wait for on a
                    // local channel.
                    let row = inner.store.run(run.id).await;
                    if matches!(
                        &row,
                        Ok(Some(row)) if row.node_id != me
                            && !matches!(row.state, RunState::Queued | RunState::Running)
                    ) {
                        break;
                    }
                    // The space's gate is held meanwhile, so a migration
                    // does not wait for ever.
                    if trigger == RunTrigger::Migrate
                        && !cancelled
                        && let Ok(Some(row)) = &row
                        && row.state == RunState::Queued
                        && self.now().saturating_sub(asked_at) >= WAIT_IS_SAID
                    {
                        let another = self.migration_waits_for_another(row).await;
                        if waits_for != Some(another) {
                            waits_for = Some(another);
                            if let Some(log) = log {
                                log.hub(if another {
                                    "the migration waits until an earlier migration of this \
                                     space has ended"
                                } else {
                                    "the migration waits for a free place for a run"
                                });
                            }
                        }
                        let limit = inner.config.timeouts.queue;
                        if self.now().saturating_sub(asked_at) >= millis(limit) {
                            let limit = openseat_types::units::Duration::from_millis(
                                u64::try_from(limit.as_millis()).unwrap_or(u64::MAX),
                            );
                            let why = if another {
                                format!(
                                    "an earlier migration of this space may still be running, \
                                     two never run at the same time, and it did not end in {limit}"
                                )
                            } else {
                                format!("there was no free place for a run in {limit}")
                            };
                            if self.end_waiting(row, &why).await {
                                gave_up = Some(why);
                                break;
                            }
                        }
                    }
                }
            }
        }
        if let Some(log) = log {
            pump.finish(log);
        }
        locked(&inner.jobs.versions).remove(&run.id);
        let ended = self.run(run.id).await?;
        // After a migration the version is stored again when it becomes
        // active, which it does not if its first instance fails.
        if stored_early
            && (cancelled || ended.state != RunState::Succeeded || trigger == RunTrigger::Migrate)
        {
            self.remove_early(space.id, version.id, deployment).await;
        }
        if cancelled {
            return Err(crate::deployment::cancelled());
        }
        if let Some(why) = gave_up {
            return Err(Error::new(ErrorCode::DeployInProgress, why));
        }
        if ended.state != RunState::Succeeded {
            let reason = ended.reason.unwrap_or(ErrorCode::RunFailed);
            let message = ended
                .message
                .clone()
                .unwrap_or_else(|| format!("the run ended as {}", ended.state.as_str()));
            // The end of a migration is said by its deployment.
            let message = if trigger == RunTrigger::Migrate {
                message
            } else {
                format!(
                    "{message}. Nothing was activated; what the space served before, it still serves"
                )
            };
            return Err(
                Error::new(reason, message).with_detail(json!({ "run": ended.id.to_string() }))
            );
        }
        let output = match ended.id.to_string().parse::<OutputId>() {
            Ok(id) => inner.store.output(id).await?,
            Err(_) => None,
        };
        Ok((ended, output))
    }

    /// Removes a version that was stored for the run of another node and
    /// that does not become active. A delete that fails is tried again, and
    /// logged in the end; nobody can roll back to the version of a migration
    /// that did not succeed, and the housekeeping removes it (EL5).
    ///
    /// While another deployment of the space than `of` is not over, the
    /// version stays: this node was declared gone or its deployment was
    /// cancelled at another one, and the other deployment, begun since, has
    /// its number from the versions stored now. Only a deployment that
    /// succeeds removes the versions beyond those kept
    /// ([`Deployer::prune_versions`]); after one that fails the housekeeping
    /// does.
    pub(crate) async fn remove_early(
        &self,
        space: SpaceId,
        version: VersionId,
        of: Option<DeploymentId>,
    ) {
        let store = &self.inner.store;
        for attempt in 1..=CAS_ATTEMPTS {
            let error = match store.list_unfinished_deployments().await {
                Ok(unfinished) => {
                    if unfinished
                        .iter()
                        .any(|other| other.space_id == space && Some(other.id) != of)
                    {
                        return;
                    }
                    match store.delete_version(version, self.now()).await {
                        Ok(()) => return,
                        Err(e) => e,
                    }
                }
                Err(e) => e,
            };
            if attempt == CAS_ATTEMPTS || error == StoreError::InUse {
                tracing::warn!(
                    version = %version,
                    "a version that did not become active could not be removed: {error}"
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(50 * attempt as u64)).await;
        }
    }

    /// Removes the version of a migration that ended without success, when
    /// the node that deployed it is gone. While any deployment of the space
    /// is not over the version stays ([`Deployer::remove_early`]); the one
    /// that made it removes it itself.
    async fn without_its_version(&self, ended: &Run) {
        if ended.trigger != RunTrigger::Migrate || ended.state == RunState::Succeeded {
            return;
        }
        self.remove_early(ended.space_id, ended.version_id, None)
            .await;
    }

    /// Whether a deployment of the space is not over.
    pub(crate) async fn deploys_now(&self, space: SpaceId) -> Result<bool> {
        let unfinished = self.inner.store.list_unfinished_deployments().await?;
        Ok(unfinished.iter().any(|of| of.space_id == space))
    }

    /// Ends every run of a space, and answers how many were going. For
    /// deleting the space, after its last refusal: only the first read can
    /// fail. What the space serves is forgotten by the deletion once the
    /// space is gone (C131(6)).
    pub(crate) async fn end_runs_of(&self, space: SpaceId) -> Result<usize> {
        let inner = &self.inner;
        let unfinished: Vec<Run> = inner
            .store
            .list_unfinished_runs()
            .await?
            .into_iter()
            .filter(|run| run.space_id == space)
            .collect();
        for run in &unfinished {
            let _ = self.cancel_run(run.id, None).await;
        }
        // Waited for as long as the deletion's caller waits: the deletion
        // has stopped refusing (C126(8)).
        for run in &unfinished {
            let _ = self.wait_run(run.id).await;
        }
        Ok(unfinished.len())
    }
}

/// The deployment a run renders for.
pub(crate) struct RenderOf<'a> {
    pub deployment: DeploymentId,
    /// The run's output is copied here as it appears.
    pub log: &'a DeployLog,
    /// Becomes true when the deployment is cancelled.
    pub cancel: &'a watch::Receiver<bool>,
}

/// How [`Deployer::store_kept`] ended.
enum Stored {
    Done(Result<std::result::Result<Output, NotPublishable>>),
    /// The Hub let go of its runs: nothing is recorded.
    Released,
    /// The run was cancelled meanwhile: its output is given up.
    Cancelled,
}

/// How [`Deployer::finish_kept`] ended.
enum Kept {
    Finished(RunFinished),
    /// The Hub let go of its runs: nothing is recorded.
    Released,
    /// The run was cancelled meanwhile: its output is given up.
    Cancelled,
}

/// Appends one line of the Hub's to a run's log.
fn say_in_log(path: &std::path::Path, line: &str) {
    use std::io::Write;
    // The gate of `hub.lock` (C89): no log is written while it is shut.
    if openseat_types::shared::files::gate().is_err() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "\n[openseat] {line}");
    }
}

/// Cuts a run's log at `limit` bytes and says so in a last line. Does
/// nothing to a log within the limit. Called when the run has ended.
fn cut_log(path: &std::path::Path, limit: u64) {
    use std::io::Write;
    if openseat_types::shared::files::gate().is_err() {
        return;
    }
    let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(path) else {
        return;
    };
    if !file.metadata().is_ok_and(|meta| meta.len() > limit) {
        return;
    }
    if file.set_len(limit).is_ok() && file.seek(SeekFrom::End(0)).is_ok() {
        let _ = writeln!(
            file,
            "\n[openseat] the log ends here: the run wrote more than {} to it",
            openseat_types::units::ByteSize::from_bytes(limit)
        );
    }
}

fn exit_code_of(status: &RunStatus) -> Option<i32> {
    match status {
        RunStatus::Ended { exit_code, .. } | RunStatus::EndedUnknown { exit_code, .. } => {
            *exit_code
        }
        _ => None,
    }
}

/// Copies what a run writes to its log into a deployment's log, whole
/// lines only.
struct LogPump {
    path: std::path::PathBuf,
    offset: u64,
    partial: Vec<u8>,
}

impl LogPump {
    fn new(path: std::path::PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            partial: Vec::new(),
        }
    }

    /// The longest line that is passed on in one piece. Output without a
    /// line end is passed on in pieces of this length, so that what is
    /// kept here stays small whatever the run writes.
    const MAX_LINE: usize = 64 * 1024;

    fn pump(&mut self, log: &DeployLog) {
        for line in self.fresh_lines() {
            log.line(LogStream::Stdout, &line);
        }
    }

    /// The rest of the output of a run that is over, its last line also
    /// without a line end.
    fn finish(&mut self, log: &DeployLog) {
        loop {
            let from = self.offset;
            self.pump(log);
            if self.offset == from {
                break;
            }
        }
        if !self.partial.is_empty() {
            let last = String::from_utf8_lossy(&std::mem::take(&mut self.partial)).into_owned();
            log.line(LogStream::Stdout, &last);
        }
    }

    /// What the run wrote since the last look, as lines. An unfinished
    /// last line is kept for the next look.
    fn fresh_lines(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return lines;
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return lines;
        }
        let mut fresh = Vec::new();
        // No more than this at once; the rest comes with the next look.
        if file.take(1024 * 1024).read_to_end(&mut fresh).is_err() {
            return lines;
        }
        self.offset += fresh.len() as u64;
        self.partial.extend_from_slice(&fresh);
        let mut from = 0;
        loop {
            let rest = &self.partial[from..];
            let within = &rest[..rest.len().min(Self::MAX_LINE)];
            let (line, used) = match within.iter().position(|b| *b == b'\n') {
                Some(end) => (&within[..end], end + 1),
                None if rest.len() >= Self::MAX_LINE => {
                    // Not in the middle of a character, where that is
                    // possible.
                    let mut cut = Self::MAX_LINE;
                    while cut > Self::MAX_LINE - 3 && (within[cut - 1] & 0xC0) == 0x80 {
                        cut -= 1;
                    }
                    if within[cut - 1] >= 0xC0 {
                        cut -= 1;
                    }
                    (&within[..cut], cut)
                }
                None => break,
            };
            let text = String::from_utf8_lossy(line);
            lines.push(text.trim_end_matches('\r').to_owned());
            from += used;
        }
        self.partial.drain(..from);
        lines
    }
}

#[cfg(test)]
mod log_pump_tests {
    use super::LogPump;
    use std::io::Write;

    #[test]
    fn output_without_a_line_end_is_passed_on_in_pieces_and_not_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("run.log");
        let mut file = std::fs::File::create(&path).unwrap();
        let mut pump = LogPump::new(path.clone());
        assert!(pump.fresh_lines().is_empty());

        file.write_all(b"one\r\ntwo\nthr").unwrap();
        assert_eq!(pump.fresh_lines(), ["one", "two"]);
        file.write_all(b"ee\n").unwrap();
        assert_eq!(pump.fresh_lines(), ["three"]);

        // Five megabytes and no line end: every look passes on what it
        // read, in pieces, and keeps less than one piece.
        let mut passed = 0;
        for _ in 0..5 {
            file.write_all(&vec![b'x'; 1024 * 1024]).unwrap();
            loop {
                let lines = pump.fresh_lines();
                if lines.is_empty() {
                    break;
                }
                assert!(lines.iter().all(|line| line.len() <= LogPump::MAX_LINE));
                passed += lines.iter().map(String::len).sum::<usize>();
                assert!(pump.partial.len() < LogPump::MAX_LINE);
            }
        }
        file.write_all(b"\nlast\n").unwrap();
        let lines = pump.fresh_lines();
        passed += lines[0].len();
        assert_eq!(passed, 5 * 1024 * 1024);
        assert_eq!(lines[1], "last");
        assert!(pump.partial.is_empty());
    }

    #[test]
    fn a_piece_does_not_end_inside_a_character() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("run.log");
        // One byte, then characters of three bytes: a cut at a fixed
        // length would fall inside one.
        let text = format!("a{}", "€".repeat(LogPump::MAX_LINE));
        std::fs::write(&path, &text).unwrap();
        let mut pump = LogPump::new(path);
        let mut joined = String::new();
        loop {
            let lines = pump.fresh_lines();
            if lines.is_empty() {
                break;
            }
            for line in lines {
                assert!(!line.contains('\u{fffd}'));
                joined.push_str(&line);
            }
        }
        joined.push_str(&String::from_utf8(pump.partial.clone()).unwrap());
        assert_eq!(joined, text);
    }
}

/// What [`Deployer::take_over_run`] came to.
#[derive(Clone, Debug, PartialEq)]
pub enum TakeOver {
    /// The run is this member's now: the stored row.
    Taken(Box<Run>),
    /// It was not moved and will not be: another member took it, it
    /// ended, or it was this member's already.
    No,
    /// It was not moved, and why is not known: its member still lives,
    /// or the store did not say. Asking again later may move it.
    Unknown,
}
