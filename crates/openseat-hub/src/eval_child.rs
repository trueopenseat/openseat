//! Evaluating a definition for the first time, in a process of its own.
//!
//! A text that has never been evaluated here may end the process that
//! evaluates it: the engine's limits of time and memory are checked
//! between statements, and one expression can use up the stack or ask
//! for more memory than there is. So the Hub never evaluates such a text
//! in its own process first. It starts itself again as
//! `openseat-hub eval-definition`, writes the request to the child's
//! standard input and reads the result from its standard output. That
//! goes for the text of `POST /content-types/check` and for each new or
//! changed file of the operator's directory, at start and at a reload;
//! only a text the child loaded is then evaluated by the Hub itself.
//!
//! The child opens no database, no key and no socket. It has the
//! evaluation limits of `[content_types]`; the parent stops it after a
//! hard time limit, whatever it is doing, and the child ends itself two
//! seconds later where the parent may not stop it (in the Hub's pod under
//! the container runtime's default AppArmor profile, one process of the
//! container may not signal another); and one runs at a time.
//!
//! Where the Hub's own sandbox lets a process lower its resource limits,
//! the child also limits its address space, its processor time and the
//! files it may open or write. The packaged service allows that. Whether
//! it is allowed is found out by a child that tries. Where it is not, a
//! check of a text from a request is refused unless the configuration
//! allows it (`content_types.check_without_limits`); the operator's own
//! files are still loaded through a child, which the parent stops by
//! time and the kernel ends first when memory runs out.
//!
//! `detect` and `plan` of an operator's definition are evaluated in a
//! child as well, at every call: for a deployment, for `content-types
//! detect` and wherever else the registry is asked (see
//! `openseat_content::Outside`). A text that loaded can still build, when
//! one of its functions is called with a particular bundle, a value that
//! uses up the stack of the process that holds it. Deployments have
//! `MAX_OUTSIDE_PLANS` such children at a time and detections
//! `MAX_OUTSIDE_DETECTS`, apart from each other and from the one turn of
//! the checks: a detection, which any reader may ask for, cannot hold up
//! a deployment. A place is taken before a thread is made for the wait.
//! The child of a deployment that was cancelled or ran out of time is
//! ended, and its place given back, when that happens and not at the
//! child's time limit (`BundleFacts::given_up`).
//! The children are started also where a child cannot lower its limits:
//! the definitions are the operator's own, and the parent's time limit
//! holds everywhere. The built-in definitions are evaluated in the Hub's
//! process.
//!
//! The new or changed files of one reload are loaded by one child, all
//! of them. It answers file by file, and the parent gives each file the
//! time limit of one check. A file at which the child ends or stops
//! answering is the one refused; the files after it go to a new child.
//!
//! What the child inherits: nothing but its three pipes. The Hub opens
//! every file, socket and database with the close-on-exec flag: the
//! standard library, tokio, rustix (`OFlags::CLOEXEC` where this crate
//! opens a file itself) and SQLite all set it. Closing every descriptor
//! above 2 between `fork` and `exec` would need `pre_exec`, which is
//! `unsafe` and forbidden here. A test of this crate lists the
//! descriptors a child of a running Hub has.

use openseat_content::{CheckInput, Limits, Outside, OutsideAnswer, OutsideCall, Platform};
use openseat_types::api::content_types::{
    CheckError, CheckRequest, CheckResult, DetectFile, DetectRequest, MAX_DETECT_CONTENT_BYTES,
};
use openseat_types::ports::BundleFacts;
use openseat_types::{Error, ErrorCode};
use rustix::process::{Resource, Rlimit, setrlimit};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The name of the child's command, which is not listed in the help.
pub const COMMAND: &str = "eval-definition";

/// The most bytes read from the child, and by the child.
const MAX_MESSAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Address space the child may have beyond the evaluation's memory
/// limit: the program, its threads' stacks and the allocator's reserve.
/// Measured: the unoptimized program evaluates a definition within 96
/// MiB of address space and not within 64.
const ADDRESS_SPACE_BASE: u64 = 256 * 1024 * 1024;

/// How many times the evaluation's memory limit the child may have on
/// top of the base. The engine counts what a definition holds between
/// statements; a statement may hold as much again while it runs. One
/// expression that asks for more than this is refused by the kernel at
/// once, and the child ends without having used the memory.
const ADDRESS_SPACE_FACTOR: u64 = 2;

/// The most the parent reads of what the child writes about its own end.
const MAX_DIAGNOSTIC_BYTES: u64 = 8 * 1024;

/// The most checks that wait for their turn; a further one is refused.
const MAX_WAITING: usize = 4;

/// The longest a check waits for its turn.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// The most calls of `plan` of operator types that run at a time, each
/// in a child: deployments.
const MAX_OUTSIDE_PLANS: usize = 4;

/// The most detections over the operator's types that run at a time,
/// each in a child. Apart from the plans.
const MAX_OUTSIDE_DETECTS: usize = 2;

/// How long after the parent's hard time limit a child ends itself
/// (`ChildRequest::deadline_ms`): the parent stops it first where it may.
const SELF_DEADLINE_GRACE: Duration = Duration::from_secs(2);

/// The code a child exits with when it ends itself at its deadline.
pub const DEADLINE_EXIT_CODE: i32 = 124;

/// The most text of new files handed to one child at a reload; more is
/// spread over several children.
const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// A file whose text a child loads, to say whether it loads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewFile {
    pub file_name: String,
    pub source: String,
}

/// Why a text did not load: the message, and the line where one is known.
pub type Refusal = (String, Option<u32>);

/// Splits items of `sizes` bytes into runs of at most `max` bytes, each
/// of at least one item, in order. What is handed to one child must fit
/// in one message to it.
fn batches(sizes: &[usize], max: usize) -> Vec<std::ops::Range<usize>> {
    let mut runs = Vec::new();
    let mut start = 0;
    let mut bytes = 0usize;
    for (at, size) in sizes.iter().enumerate() {
        if at > start && bytes.saturating_add(*size) > max {
            runs.push(start..at);
            start = at;
            bytes = 0;
        }
        bytes = bytes.saturating_add(*size);
    }
    if start < sizes.len() {
        runs.push(start..sizes.len());
    }
    runs
}

/// Places for work that goes on in children: so many at a time. Taken
/// by a thread that may block, before it makes anything for the work.
struct Slots {
    free: std::sync::Mutex<usize>,
    freed: std::sync::Condvar,
}

/// One place, given back when dropped.
struct Slot<'a>(&'a Slots);

impl Slots {
    fn new(count: usize) -> Slots {
        Slots {
            free: std::sync::Mutex::new(count),
            freed: std::sync::Condvar::new(),
        }
    }

    /// A place, waiting for one for at most `wait`.
    fn take(&self, wait: Duration) -> Option<Slot<'_>> {
        let free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let (mut free, _) = self
            .freed
            .wait_timeout_while(free, wait, |free| *free == 0)
            .unwrap_or_else(|e| e.into_inner());
        if *free == 0 {
            return None;
        }
        *free -= 1;
        Some(Slot(self))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.0.freed.notify_one();
    }
}

/// What the parent writes to the child.
#[derive(Debug, Serialize, Deserialize)]
struct ChildRequest {
    file_name: String,
    source: String,
    /// Only whether the text loads, with the message a reload gives.
    load_only: bool,
    project: Option<DetectRequest>,
    builtin: Vec<String>,
    space_kinds: BTreeMap<String, String>,
    platform: Platform,
    eval_timeout_ms: u64,
    eval_memory: u64,
    max_file: u64,
    /// Processor seconds after which the kernel ends the child, should
    /// the parent not be there to do it.
    cpu_seconds: u64,
    /// Whether the child may lower its own resource limits here.
    set_limits: bool,
    /// Milliseconds after which the child ends itself, a little after
    /// the parent's hard time limit; 0 for none. The parent's own stop
    /// can be refused: in the Hub's pod, which runs under the container
    /// runtime's default AppArmor profile, one process of the container
    /// may not signal another, and a child that waits for nothing the
    /// processor limit counts would run on for ever.
    #[serde(default)]
    deadline_ms: u64,
    /// Texts to load one after another, instead of `source`. The child
    /// answers with one entry per text: nothing, or why it did not load.
    #[serde(default)]
    load_many: Vec<NewFile>,
    /// A call of `detect` or `plan` of an operator's definition, instead
    /// of a check. The child answers with an `OutsideAnswer`.
    #[serde(default)]
    outside: Option<OutsideCall>,
    /// Several such calls about the same bundle, instead of one. The
    /// child answers with one `OutsideAnswer` per call.
    #[serde(default)]
    outside_many: Vec<OutsideCall>,
    /// The unpacked bundle the call is about, which the child lists and
    /// reads itself. Without it the call is about `project`.
    #[serde(default)]
    bundle_dir: Option<PathBuf>,
}

impl ChildRequest {
    /// A request with nothing in it but whether limits are set.
    fn empty(set_limits: bool) -> ChildRequest {
        ChildRequest {
            file_name: String::new(),
            source: String::new(),
            load_only: false,
            project: None,
            builtin: Vec::new(),
            space_kinds: BTreeMap::new(),
            platform: Platform::default(),
            eval_timeout_ms: 0,
            eval_memory: 0,
            max_file: 0,
            cpu_seconds: 0,
            set_limits,
            deadline_ms: 0,
            load_many: Vec::new(),
            outside: None,
            outside_many: Vec::new(),
            bundle_dir: None,
        }
    }

    fn limits(&self) -> Limits {
        Limits {
            eval_timeout: Duration::from_millis(self.eval_timeout_ms),
            eval_memory: self.eval_memory,
            max_file: self.max_file,
        }
    }
}

/// Lowers the limits of this process. Each is tried; one that the kernel
/// refuses leaves the others in place.
fn lower_limits(request: &ChildRequest) {
    let fixed = |n: u64| Rlimit {
        current: Some(n),
        maximum: Some(n),
    };
    let address_space =
        ADDRESS_SPACE_BASE.saturating_add(request.eval_memory.saturating_mul(ADDRESS_SPACE_FACTOR));
    for (resource, limit) in [
        (Resource::Core, fixed(0)),
        (Resource::As, fixed(address_space)),
        (Resource::Cpu, fixed(request.cpu_seconds.max(1))),
        // Nothing is written to a file: the result goes to a pipe.
        (Resource::Fsize, fixed(0)),
        (Resource::Nofile, fixed(16)),
    ] {
        let _ = setrlimit(resource, limit);
    }
}

/// Ends this process `after` from now, whatever it is doing: a thread
/// that sleeps and then exits with [`DEADLINE_EXIT_CODE`]. It exits rather
/// than aborts: under the container runtime's AppArmor profile, where
/// the Hub may not signal its child, the child may not signal itself
/// either, and an `abort` then ends in a fault and a core dump.
fn end_after(after: Duration) {
    let _ = std::thread::Builder::new()
        .name("deadline".to_owned())
        .spawn(move || {
            std::thread::sleep(after);
            eprintln!(
                "openseat-hub {COMMAND}: the hard time limit passed, and the process ends itself"
            );
            std::process::exit(DEADLINE_EXIT_CODE);
        });
}

/// The deadline a child is given for a hard time limit of `limit`.
fn deadline_ms(limit: Duration) -> u64 {
    u64::try_from(limit.saturating_add(SELF_DEADLINE_GRACE).as_millis()).unwrap_or(u64::MAX)
}

/// Makes this process the first one the kernel ends when memory runs
/// out, so that a definition that fills memory does not take the Hub
/// with it. A process may always raise its own score.
fn prefer_as_oom_victim() {
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
}

/// Whether each text of the request loads: one line per text, written
/// as soon as it is known, so that the parent knows which text the
/// child is at.
fn load_many(request: &ChildRequest) -> ExitCode {
    let limits = request.limits();
    let mut stdout = std::io::stdout();
    for file in &request.load_many {
        let answer = openseat_content::load_error(&file.file_name, &file.source, &limits)
            .map(|(message, line)| CheckError { line, message });
        let Ok(mut line) = serde_json::to_vec(&answer) else {
            return ExitCode::FAILURE;
        };
        line.push(b'\n');
        if stdout.write_all(&line).is_err() || stdout.flush().is_err() {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Calls of `detect` or `plan` of the operator's definitions, about the
/// bundle of the request.
fn answers(request: &ChildRequest, calls: &[OutsideCall]) -> Vec<OutsideAnswer> {
    let limits = request.limits();
    let all = |facts: &dyn BundleFacts| {
        calls
            .iter()
            .map(|call| openseat_content::answer_outside(call, facts, &limits))
            .collect()
    };
    match &request.bundle_dir {
        Some(dir) => match openseat_deploy::bundle::UnpackedBundle::open(dir) {
            Ok(bundle) => all(&bundle),
            Err(error) => calls
                .iter()
                .map(|call| match call.work {
                    openseat_content::OutsideWork::Detect => {
                        OutsideAnswer::Detect(Err(error.clone()))
                    }
                    openseat_content::OutsideWork::Plan { .. } => {
                        OutsideAnswer::Plan(Err(error.clone()))
                    }
                })
                .collect(),
        },
        None => all(&request.project.clone().unwrap_or_default().into_facts()),
    }
}

fn evaluate(request: &ChildRequest) -> CheckResult {
    let limits = request.limits();
    if request.load_only {
        let errors = openseat_content::load_error(&request.file_name, &request.source, &limits)
            .map(|(message, line)| CheckError { line, message })
            .into_iter()
            .collect();
        return CheckResult {
            errors,
            ..CheckResult::default()
        };
    }
    let facts = request.project.clone().map(DetectRequest::into_facts);
    openseat_content::check(&CheckInput {
        file_name: &request.file_name,
        source: &request.source,
        project: facts
            .as_ref()
            .map(|f| f as &dyn openseat_types::ports::BundleFacts),
        builtin: &request.builtin,
        space_kinds: &request.space_kinds,
        platform: &request.platform,
        limits: &limits,
    })
}

/// The child: `openseat-hub eval-definition`. Reads one request from
/// standard input and writes one result to standard output. With
/// `probe`, it only tries to lower a limit and says so by ending well.
pub fn run(probe: bool) -> ExitCode {
    if probe {
        // Where the Hub's sandbox forbids the call, the kernel ends this
        // process here, and the parent sees it.
        return match setrlimit(
            Resource::Core,
            Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    prefer_as_oom_victim();
    let mut input = Vec::new();
    if std::io::stdin()
        .take(MAX_MESSAGE_BYTES)
        .read_to_end(&mut input)
        .is_err()
    {
        return ExitCode::FAILURE;
    }
    let Ok(request) = serde_json::from_slice::<ChildRequest>(&input) else {
        eprintln!("openseat-hub {COMMAND}: this command is run by the Hub itself");
        return ExitCode::FAILURE;
    };
    drop(input);
    if request.deadline_ms > 0 {
        end_after(Duration::from_millis(request.deadline_ms));
    }
    if request.set_limits {
        lower_limits(&request);
    }
    if !request.load_many.is_empty() {
        return load_many(&request);
    }
    let output = if let Some(call) = &request.outside {
        serde_json::to_vec(&answers(&request, std::slice::from_ref(call)).pop())
    } else if !request.outside_many.is_empty() {
        serde_json::to_vec(&answers(&request, &request.outside_many))
    } else {
        serde_json::to_vec(&evaluate(&request))
    };
    let Ok(output) = output else {
        return ExitCode::FAILURE;
    };
    let mut stdout = std::io::stdout();
    if stdout.write_all(&output).is_err() || stdout.flush().is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// What a check needs to know about the server.
#[derive(Clone, Debug)]
pub struct CheckSetting {
    pub builtin: Vec<String>,
    pub space_kinds: BTreeMap<String, String>,
    pub platform: Platform,
    pub limits: Limits,
}

/// Why a child gave no result.
#[derive(Debug, PartialEq, Eq)]
enum ChildFailure {
    /// The hard time limit passed and the child was stopped.
    TimedOut,
    /// The child wrote more than a result may be, and was stopped.
    TooLarge,
    /// The child used up its stack and was ended.
    Stack,
    /// The child asked for more memory than it may have, or the kernel
    /// ended it.
    Memory,
    /// The child could not be started, ended badly in another way, or
    /// wrote something that is not a result.
    Broken(String),
    /// Nobody waited for the result any more, and the child was stopped.
    GivenUp,
}

/// Says whether whoever asked no longer waits for the result.
type GivenUp<'a> = &'a (dyn Fn() -> bool + Sync);

/// For a result somebody waits for until it is there.
fn waited_for() -> bool {
    false
}

/// How often a wait for a child looks whether it was given up.
const GIVEN_UP_POLL: Duration = Duration::from_millis(50);

impl ChildFailure {
    /// What to tell the person whose definition it was.
    fn message(&self, limit: Duration) -> String {
        match self {
            ChildFailure::TimedOut => format!(
                "the definition did not finish: the process that evaluated it was stopped \
                 after {} s. A definition must answer within `content_types.eval_timeout`; \
                 look for a loop that does not end (plan.script_limit)",
                limit.as_secs()
            ),
            ChildFailure::TooLarge => format!(
                "the definition's result is larger than {} MiB, the most a result may be \
                 (plan.script_limit)",
                MAX_MESSAGE_BYTES / (1024 * 1024)
            ),
            ChildFailure::Stack => "the definition nests values or calls too deeply: the \
                 process that evaluated it used up its stack and was ended. Look for a value \
                 built inside itself many thousand times (plan.script_limit)"
                .to_owned(),
            ChildFailure::Memory => "the definition builds a value larger than the memory a \
                 definition may use: the process that evaluated it was ended. Look for a \
                 multiplication of a list or a text by a very large number \
                 (plan.script_limit)"
                .to_owned(),
            ChildFailure::Broken(why) => {
                format!("the definition could not be evaluated: {why}. The Hub's log says more")
            }
            ChildFailure::GivenUp => "the definition was not evaluated to the end: the \
                 deployment it was evaluated for was cancelled or ran out of time"
                .to_owned(),
        }
    }
}

/// How a child that ended badly ended, from its status and from what the
/// Rust runtime wrote before it gave up.
fn died(status: std::process::ExitStatus, diagnostic: &str) -> ChildFailure {
    const SIGKILL: i32 = 9;
    const SIGSEGV: i32 = 11;
    const SIGXCPU: i32 = 24;
    if diagnostic.contains("overflowed its stack") || status.signal() == Some(SIGSEGV) {
        ChildFailure::Stack
    } else if diagnostic.contains("memory allocation of") || status.signal() == Some(SIGKILL) {
        // Refused under the limit of its address space, or ended by the
        // kernel for lack of memory.
        ChildFailure::Memory
    } else if status.signal() == Some(SIGXCPU) || status.code() == Some(DEADLINE_EXIT_CODE) {
        ChildFailure::TimedOut
    } else {
        ChildFailure::Broken(format!(
            "the evaluating process ended without a result ({status})"
        ))
    }
}

/// The program that is started as the child, and what is known of it.
struct Program {
    path: PathBuf,
    /// Whether a child may lower its resource limits, once a child that
    /// tried has said so.
    may_limit: tokio::sync::Mutex<Option<bool>>,
}

impl Program {
    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.path);
        command
            .arg(COMMAND)
            .args(args)
            // Nothing of the Hub's environment, and nothing of its
            // directory.
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Whether a child may lower its own limits under the Hub's sandbox.
    /// A probe that could not be started says nothing, and the next call
    /// tries again.
    async fn limits_available(&self) -> bool {
        let mut known = self.may_limit.lock().await;
        if let Some(allowed) = *known {
            return allowed;
        }
        let mut child = match self.command(&["--probe"]).spawn() {
            Ok(child) => child,
            Err(e) => {
                tracing::warn!(
                    "the Hub could not start a process of its own to find out whether it may \
                     lower resource limits: {e}"
                );
                return false;
            }
        };
        let allowed = match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
            Ok(Ok(status)) => status.success(),
            Ok(Err(_)) => return false,
            Err(_) => {
                let _ = child.kill().await;
                return false;
            }
        };
        if !allowed {
            tracing::warn!(
                "a process of the Hub may not lower its resource limits here. The definitions \
                 of the operator's directory are loaded with the evaluation limits and the \
                 time limit only, and `content-types check` is refused unless \
                 `content_types.check_without_limits` is set. The packaged service allows a \
                 process to lower its limits"
            );
        }
        *known = Some(allowed);
        allowed
    }

    #[cfg(test)]
    async fn run_child(&self, input: &[u8], limit: Duration) -> Result<Vec<u8>, ChildFailure> {
        self.run_child_unless(input, limit, &waited_for).await
    }

    /// Runs a child to its result, for at most `limit`, and stops it
    /// earlier when `given_up` says that nobody waits for the result.
    async fn run_child_unless(
        &self,
        input: &[u8],
        limit: Duration,
        given_up: GivenUp<'_>,
    ) -> Result<Vec<u8>, ChildFailure> {
        let broken = |what: &str, e: &dyn std::fmt::Display| {
            ChildFailure::Broken(format!("the evaluating process {what} ({e})"))
        };
        if given_up() {
            return Err(ChildFailure::GivenUp);
        }
        let mut child = self
            .command(&[])
            .spawn()
            .map_err(|e| broken("could not be started", &e))?;
        let mut stdin = child.stdin.take().expect("the child's input is piped");
        let mut stdout = child.stdout.take().expect("the child's output is piped");
        let mut stderr = child
            .stderr
            .take()
            .expect("the child's diagnostics are piped");
        let work = async {
            let write = async {
                // A child that ends early closes its input; what it says
                // by ending matters, not the failed write.
                let _ = stdin.write_all(input).await;
                drop(stdin);
            };
            let read = async {
                let mut output = Vec::new();
                (&mut stdout)
                    .take(MAX_MESSAGE_BYTES + 1)
                    .read_to_end(&mut output)
                    .await
                    .map(|_| output)
            };
            let diagnose = async {
                let mut said = Vec::new();
                let _ = (&mut stderr)
                    .take(MAX_DIAGNOSTIC_BYTES)
                    .read_to_end(&mut said)
                    .await;
                said
            };
            let ((), output) = tokio::join!(write, read);
            let output = output?;
            if output.len() as u64 > MAX_MESSAGE_BYTES {
                // It would wait for ever for its output to be read.
                return Ok(None);
            }
            // What the Rust runtime says before it gives up is a line or
            // two, written after the output was closed or instead of it.
            let said = diagnose.await;
            let status = child.wait().await?;
            Ok::<_, std::io::Error>(Some((status, output, said)))
        };
        let abandoned = async {
            while !given_up() {
                tokio::time::sleep(GIVEN_UP_POLL).await;
            }
        };
        let outcome = tokio::select! {
            outcome = tokio::time::timeout(limit, work) => Some(outcome),
            () = abandoned => None,
        };
        match outcome {
            None => {
                // Ended and waited for, so that nothing of it is left
                // when the place it had is given to another.
                let _ = child.kill().await;
                Err(ChildFailure::GivenUp)
            }
            Some(Err(_)) => {
                let _ = child.kill().await;
                Err(ChildFailure::TimedOut)
            }
            Some(Ok(Err(e))) => {
                let _ = child.kill().await;
                Err(broken("failed", &e))
            }
            Some(Ok(Ok(None))) => {
                let _ = child.kill().await;
                Err(ChildFailure::TooLarge)
            }
            Some(Ok(Ok(Some((status, output, said))))) => {
                if status.success() {
                    Ok(output)
                } else {
                    Err(died(status, &String::from_utf8_lossy(&said)))
                }
            }
        }
    }

    /// Loads `files` in one child that answers with a line per file.
    /// Returns the answers it gave, in order, and why it gave no more
    /// if it gave fewer than there are files. Each answer may take
    /// `per_file`.
    async fn load_stream(
        &self,
        files: &[NewFile],
        limits: &Limits,
        per_file: Duration,
        set_limits: bool,
    ) -> (Vec<Option<CheckError>>, Option<ChildFailure>) {
        use tokio::io::AsyncBufReadExt;
        let broken = |what: &str, e: &dyn std::fmt::Display| {
            ChildFailure::Broken(format!("the evaluating process {what} ({e})"))
        };
        let count = u64::try_from(files.len()).unwrap_or(u64::MAX);
        let request = ChildRequest {
            load_many: files.to_vec(),
            eval_timeout_ms: u64::try_from(limits.eval_timeout.as_millis()).unwrap_or(u64::MAX),
            eval_memory: limits.eval_memory,
            max_file: limits.max_file,
            cpu_seconds: per_file.as_secs().saturating_mul(count).saturating_add(1),
            deadline_ms: deadline_ms(
                per_file.saturating_mul(u32::try_from(count).unwrap_or(u32::MAX)),
            ),
            ..ChildRequest::empty(set_limits)
        };
        let input = match serde_json::to_vec(&request) {
            Ok(input) => input,
            Err(e) => return (Vec::new(), Some(broken("could not be asked", &e))),
        };
        let mut child = match self.command(&[]).spawn() {
            Ok(child) => child,
            Err(e) => return (Vec::new(), Some(broken("could not be started", &e))),
        };
        let mut stdin = child.stdin.take().expect("the child's input is piped");
        let stdout = child.stdout.take().expect("the child's output is piped");
        let mut stderr = child
            .stderr
            .take()
            .expect("the child's diagnostics are piped");
        // The child reads all of its input before it evaluates anything.
        // One that ends early closes its input; what it says by ending
        // matters, not the failed write.
        if tokio::time::timeout(per_file, async {
            let _ = stdin.write_all(&input).await;
            drop(stdin);
        })
        .await
        .is_err()
        {
            let _ = child.kill().await;
            return (Vec::new(), Some(ChildFailure::TimedOut));
        }
        let mut lines = tokio::io::BufReader::new(stdout.take(MAX_MESSAGE_BYTES));
        let mut answers = Vec::with_capacity(files.len());
        while answers.len() < files.len() {
            let mut line = Vec::new();
            match tokio::time::timeout(per_file, lines.read_until(b'\n', &mut line)).await {
                Err(_) => {
                    let _ = child.kill().await;
                    return (answers, Some(ChildFailure::TimedOut));
                }
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    return (answers, Some(broken("failed", &e)));
                }
                Ok(Ok(_)) if line.ends_with(b"\n") => {
                    match serde_json::from_slice::<Option<CheckError>>(&line) {
                        Ok(answer) => answers.push(answer),
                        Err(e) => {
                            let _ = child.kill().await;
                            return (answers, Some(broken("wrote no result", &e)));
                        }
                    }
                }
                // The output ended: the child did.
                Ok(Ok(_)) => {
                    let ended = tokio::time::timeout(Duration::from_secs(5), async {
                        let mut said = Vec::new();
                        let _ = (&mut stderr)
                            .take(MAX_DIAGNOSTIC_BYTES)
                            .read_to_end(&mut said)
                            .await;
                        (child.wait().await, said)
                    })
                    .await;
                    let failure = match ended {
                        Ok((Ok(status), _)) if status.success() => ChildFailure::Broken(
                            "the evaluating process ended before it answered for every file"
                                .to_owned(),
                        ),
                        Ok((Ok(status), said)) => died(status, &String::from_utf8_lossy(&said)),
                        Ok((Err(e), _)) => broken("failed", &e),
                        Err(_) => {
                            let _ = child.kill().await;
                            ChildFailure::TimedOut
                        }
                    };
                    return (answers, Some(failure));
                }
            }
        }
        // Every file has its answer; the child is ended when dropped.
        (answers, None)
    }

    /// One evaluation in a child, which the parent stops after `limit`.
    async fn evaluate<T: serde::de::DeserializeOwned>(
        &self,
        request: ChildRequest,
        limits: &Limits,
        limit: Duration,
    ) -> Result<T, ChildFailure> {
        self.evaluate_unless(request, limits, limit, &waited_for)
            .await
    }

    /// One evaluation in a child, which the parent stops after `limit`
    /// or when `given_up` says that nobody waits for it.
    async fn evaluate_unless<T: serde::de::DeserializeOwned>(
        &self,
        mut request: ChildRequest,
        limits: &Limits,
        limit: Duration,
        given_up: GivenUp<'_>,
    ) -> Result<T, ChildFailure> {
        request.eval_timeout_ms =
            u64::try_from(limits.eval_timeout.as_millis()).unwrap_or(u64::MAX);
        request.eval_memory = limits.eval_memory;
        request.max_file = limits.max_file;
        request.cpu_seconds = limit.as_secs() + 1;
        request.deadline_ms = deadline_ms(limit);
        let input = serde_json::to_vec(&request)
            .map_err(|e| ChildFailure::Broken(format!("the request could not be written ({e})")))?;
        let output = self.run_child_unless(&input, limit, given_up).await?;
        serde_json::from_slice::<T>(&output).map_err(|e| {
            ChildFailure::Broken(format!("the evaluating process wrote no result ({e})"))
        })
    }
}

/// Runs evaluations of texts that are new to the Hub, one at a time,
/// each in a child process.
pub struct Checker {
    program: Arc<Program>,
    turn: tokio::sync::Mutex<()>,
    /// Checks that wait for `turn`.
    waiting: AtomicUsize,
    /// Held while the operator's directory is read and its definitions
    /// replaced, so that two reloads cannot install in the wrong order.
    loading: tokio::sync::Mutex<()>,
}

/// One fewer waiting when dropped, however the wait ends.
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Checker {
    /// A checker that starts the Hub's own program: the one that is
    /// running, also after its file was replaced by an upgrade.
    pub fn of_this_program() -> Checker {
        let running = Path::new("/proc/self/exe");
        let program = if running.exists() {
            running.to_path_buf()
        } else {
            std::env::current_exe().unwrap_or_else(|_| running.to_path_buf())
        };
        Self::new(program)
    }

    /// A checker that starts `program` as the child. For tests, which run
    /// in a program that is not the Hub's.
    pub fn new(program: impl Into<PathBuf>) -> Checker {
        Checker {
            program: Arc::new(Program {
                path: program.into(),
                may_limit: tokio::sync::Mutex::new(None),
            }),
            turn: tokio::sync::Mutex::new(()),
            waiting: AtomicUsize::new(0),
            loading: tokio::sync::Mutex::new(()),
        }
    }

    /// Where the registry sends `detect` and `plan` of the operator's
    /// definitions: children of the same program as this checker's.
    pub fn outside(&self) -> Arc<dyn Outside> {
        Arc::new(OutsideChild {
            program: Arc::clone(&self.program),
            plans: Slots::new(MAX_OUTSIDE_PLANS),
            detects: Slots::new(MAX_OUTSIDE_DETECTS),
            max_wait: MAX_WAIT,
        })
    }

    /// The lock of a reload: see `content_dir::load`.
    pub fn loading(&self) -> &tokio::sync::Mutex<()> {
        &self.loading
    }

    /// The hard time limit of one check: the three evaluations it may
    /// make (the load, `detect` and `plan`), each with the grace the
    /// engine gives, and the start of the process.
    pub fn time_limit(limits: &Limits) -> Duration {
        limits.eval_timeout * 4 + Duration::from_secs(5)
    }

    /// Whether a child may lower its own limits under the Hub's sandbox.
    pub async fn limits_available(&self) -> bool {
        self.program.limits_available().await
    }

    #[cfg(test)]
    async fn run_child(&self, input: &[u8], limit: Duration) -> Result<Vec<u8>, ChildFailure> {
        self.program.run_child(input, limit).await
    }

    async fn evaluate(
        &self,
        request: ChildRequest,
        limits: &Limits,
    ) -> Result<CheckResult, ChildFailure> {
        self.program
            .evaluate(request, limits, Self::time_limit(limits))
            .await
    }

    /// Whether the text of a file of the operator's directory loads,
    /// found out in a child. `Err` is why it does not, with the line
    /// where one is known. The Hub evaluates the text itself only after
    /// this said `Ok`.
    pub async fn vet(
        &self,
        file_name: &str,
        source: &str,
        limits: &Limits,
    ) -> Result<(), (String, Option<u32>)> {
        let set_limits = self.limits_available().await;
        let _turn = self.turn.lock().await;
        let request = ChildRequest {
            file_name: file_name.to_owned(),
            source: source.to_owned(),
            load_only: true,
            ..ChildRequest::empty(set_limits)
        };
        match self.evaluate(request, limits).await {
            Ok(result) => match result.errors.into_iter().next() {
                None => Ok(()),
                Some(error) => Err((error.message, error.line)),
            },
            Err(failure) => {
                tracing::warn!(
                    file = file_name,
                    "the definition `{file_name}` was not loaded: {failure:?}"
                );
                Err((failure.message(Self::time_limit(limits)), None))
            }
        }
    }

    /// Whether each of `files` loads, found out by one child that loads
    /// them all, one after another, and answers after each. A file at
    /// which the child ends, or takes longer than one check may, is
    /// refused with the reason, and a new child goes on with the files
    /// after it.
    pub async fn vet_many(&self, files: &[NewFile], limits: &Limits) -> Vec<Result<(), Refusal>> {
        self.vet_many_within(files, limits, Self::time_limit(limits))
            .await
    }

    /// As [`Checker::vet_many`], with the time one file may take.
    async fn vet_many_within(
        &self,
        files: &[NewFile],
        limits: &Limits,
        per_file: Duration,
    ) -> Vec<Result<(), Refusal>> {
        let set_limits = self.limits_available().await;
        let _turn = self.turn.lock().await;
        let mut results = Vec::with_capacity(files.len());
        let sizes: Vec<usize> = files
            .iter()
            .map(|file| file.file_name.len() + file.source.len())
            .collect();
        for batch in batches(&sizes, MAX_BATCH_BYTES) {
            let mut rest = &files[batch];
            while !rest.is_empty() {
                let (answers, failure) = self
                    .program
                    .load_stream(rest, limits, per_file, set_limits)
                    .await;
                let answered = answers.len();
                results.extend(answers.into_iter().map(|answer| match answer {
                    None => Ok(()),
                    Some(error) => Err((error.message, error.line)),
                }));
                rest = &rest[answered..];
                let Some(failure) = failure else {
                    continue;
                };
                // The child ended or hung at the first file without an
                // answer.
                let Some((file, later)) = rest.split_first() else {
                    break;
                };
                tracing::warn!(
                    file = file.file_name,
                    "the definition `{}` was not loaded: {failure:?}",
                    file.file_name
                );
                results.push(Err((failure.message(per_file), None)));
                rest = later;
            }
        }
        results
    }

    /// Checks the definition of `request`. Never fails: what went wrong,
    /// with the definition or with the check itself, is in the result's
    /// errors.
    ///
    /// The text comes from a request. Where the child cannot be given
    /// limits of memory and processor time, the check is refused unless
    /// `allow_unlimited`.
    pub async fn check(
        &self,
        request: CheckRequest,
        setting: CheckSetting,
        allow_unlimited: bool,
    ) -> CheckResult {
        let failed = |message: String| CheckResult {
            errors: vec![CheckError {
                line: None,
                message,
            }],
            ..CheckResult::default()
        };
        let set_limits = self.limits_available().await;
        if !set_limits && !allow_unlimited {
            return failed(
                "the check is refused: on this server a process of the Hub cannot lower its \
                 own limits of memory and processor time, so a definition from a request \
                 would be evaluated without them. The packaged service allows it; otherwise \
                 an operator can set `content_types.check_without_limits = true` in hub.toml"
                    .to_owned(),
            );
        }
        // One at a time: a check may use a processor for its whole
        // limit. Few may wait, and none for long.
        if self.waiting.fetch_add(1, Ordering::SeqCst) >= MAX_WAITING {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return failed(
                "the server is checking other definitions and more are waiting; try again in \
                 a minute"
                    .to_owned(),
            );
        }
        let turn = {
            let _waiting = Waiting(&self.waiting);
            tokio::time::timeout(MAX_WAIT, self.turn.lock()).await
        };
        let Ok(_turn) = turn else {
            return failed(format!(
                "the server was checking other definitions for more than {} s; try again in \
                 a minute",
                MAX_WAIT.as_secs()
            ));
        };
        let child_request = ChildRequest {
            file_name: request
                .file
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "definition.star".to_owned()),
            source: request.source,
            load_only: false,
            project: request.project,
            builtin: setting.builtin,
            space_kinds: setting.space_kinds,
            platform: setting.platform,
            ..ChildRequest::empty(set_limits)
        };
        match self.evaluate(child_request, &setting.limits).await {
            Ok(result) => result,
            Err(failure) => {
                tracing::warn!("a check of a content type gave no result: {failure:?}");
                failed(failure.message(Self::time_limit(&setting.limits)))
            }
        }
    }
}

/// Calls of `detect` and `plan` of the operator's definitions, each in a
/// child. See the module's text.
struct OutsideChild {
    program: Arc<Program>,
    /// Places of deployments: calls of `plan`.
    plans: Slots,
    /// Places of detections. A detection never takes a deployment's.
    detects: Slots,
    /// The longest a call waits for a place.
    max_wait: Duration,
}

/// What a child is told of facts that are not a directory: the list of
/// files, and the text of as many as a detect request may carry.
fn described(facts: &dyn BundleFacts, limits: &Limits) -> DetectRequest {
    let mut request = DetectRequest::default();
    let mut bytes = 0;
    for file in facts.files() {
        request.files.push(DetectFile {
            path: file.path.clone(),
            size: file.size,
            mode: file.mode,
        });
        if file.size > limits.max_file {
            continue;
        }
        let Some(content) = facts.read(&file.path, limits.max_file) else {
            continue;
        };
        let Ok(text) = String::from_utf8(content) else {
            continue;
        };
        if bytes + file.path.len() + text.len() > MAX_DETECT_CONTENT_BYTES {
            continue;
        }
        bytes += file.path.len() + text.len();
        request.contents.insert(file.path.clone(), text);
    }
    request
}

impl OutsideChild {
    /// What is said when the child gave no answer.
    fn failed(call: &OutsideCall, failure: &ChildFailure, limit: Duration) -> Error {
        let code = match failure {
            ChildFailure::Broken(_) => ErrorCode::PlanScriptError,
            _ => ErrorCode::PlanScriptLimit,
        };
        tracing::warn!(
            content_type = call.content_type,
            "the content type `{}` gave no answer: {failure:?}",
            call.content_type
        );
        Error::new(
            code,
            format!(
                "the content type `{}` (`{}`): {}",
                call.content_type,
                call.file_name,
                failure.message(limit)
            ),
        )
    }

    fn busy(&self, call: &OutsideCall) -> Error {
        Error::new(
            ErrorCode::PlanScriptLimit,
            format!(
                "the content type `{}` was not evaluated: the server was evaluating other \
                 definitions for more than {} s; try again in a minute",
                call.content_type,
                self.max_wait.as_secs()
            ),
        )
    }

    /// One child for one call.
    async fn one(
        &self,
        call: &OutsideCall,
        bundle_dir: Option<&Path>,
        project: Option<&DetectRequest>,
        limits: &Limits,
        given_up: GivenUp<'_>,
    ) -> Result<OutsideAnswer, Error> {
        let limit = Checker::time_limit(limits);
        let request = ChildRequest {
            file_name: call.file_name.clone(),
            project: project.cloned(),
            outside: Some(call.clone()),
            bundle_dir: bundle_dir.map(Path::to_path_buf),
            ..ChildRequest::empty(self.program.limits_available().await)
        };
        match self
            .program
            .evaluate_unless::<Option<OutsideAnswer>>(request, limits, limit, given_up)
            .await
        {
            Ok(Some(answer)) => Ok(answer),
            Ok(None) => Err(Self::failed(
                call,
                &ChildFailure::Broken("the evaluating process wrote no answer".to_owned()),
                limit,
            )),
            Err(failure) => Err(Self::failed(call, &failure, limit)),
        }
    }

    /// One child for all the calls; if it gives no result, a child for
    /// each, so that the definition that ended it is the only one
    /// without an answer.
    async fn ask(
        &self,
        calls: &[OutsideCall],
        bundle_dir: Option<&Path>,
        project: Option<&DetectRequest>,
        limits: &Limits,
        given_up: GivenUp<'_>,
    ) -> Vec<Result<OutsideAnswer, Error>> {
        if let [call] = calls {
            return vec![self.one(call, bundle_dir, project, limits, given_up).await];
        }
        // No more text than fits in one message to a child.
        let sizes: Vec<usize> = calls
            .iter()
            .map(|call| call.file_name.len() + call.source.len())
            .collect();
        let runs = batches(&sizes, MAX_BATCH_BYTES);
        if runs.len() > 1 {
            let mut answers = Vec::with_capacity(calls.len());
            for run in runs {
                answers.extend(
                    Box::pin(self.ask(&calls[run], bundle_dir, project, limits, given_up)).await,
                );
            }
            return answers;
        }
        let count = u32::try_from(calls.len()).unwrap_or(u32::MAX);
        let limit = Checker::time_limit(limits) + limits.eval_timeout.saturating_mul(count);
        let request = ChildRequest {
            project: project.cloned(),
            outside_many: calls.to_vec(),
            bundle_dir: bundle_dir.map(Path::to_path_buf),
            ..ChildRequest::empty(self.program.limits_available().await)
        };
        match self
            .program
            .evaluate_unless::<Vec<OutsideAnswer>>(request, limits, limit, given_up)
            .await
        {
            Ok(answers) if answers.len() == calls.len() => answers.into_iter().map(Ok).collect(),
            // Nobody waits for any of the answers.
            Err(ChildFailure::GivenUp) => calls
                .iter()
                .map(|call| Err(Self::failed(call, &ChildFailure::GivenUp, limit)))
                .collect(),
            outcome => {
                tracing::warn!(
                    "the process that asked {} content types gave no result ({}); each is \
                     asked on its own",
                    calls.len(),
                    match outcome {
                        Ok(_) => "another number of answers".to_owned(),
                        Err(failure) => format!("{failure:?}"),
                    }
                );
                let mut answers = Vec::with_capacity(calls.len());
                for call in calls {
                    answers.push(self.one(call, bundle_dir, project, limits, given_up).await);
                }
                answers
            }
        }
    }

    /// Waits for `ask` on a thread of its own with a runtime of its own:
    /// the registry is called from threads that may block, inside a
    /// runtime or not.
    fn wait(
        &self,
        calls: &[OutsideCall],
        facts: &dyn BundleFacts,
        limits: &Limits,
    ) -> Vec<Result<OutsideAnswer, Error>> {
        let cannot = |why: &str| -> Vec<Result<OutsideAnswer, Error>> {
            calls
                .iter()
                .map(|call| {
                    Err(Error::new(
                        ErrorCode::PlanScriptError,
                        format!(
                            "the content type `{}` could not be evaluated: {why}. The Hub's \
                             log says more",
                            call.content_type
                        ),
                    ))
                })
                .collect()
        };
        // A place first: a call that has none makes no thread and no
        // runtime, and reads nothing of the bundle.
        let detection = calls
            .iter()
            .all(|call| matches!(call.work, openseat_content::OutsideWork::Detect));
        let slots = if detection {
            &self.detects
        } else {
            &self.plans
        };
        let Some(_slot) = slots.take(self.max_wait) else {
            return calls.iter().map(|call| Err(self.busy(call))).collect();
        };
        if facts.given_up() {
            // Given up while it waited for the place.
            return calls
                .iter()
                .map(|call| Err(Self::failed(call, &ChildFailure::GivenUp, self.max_wait)))
                .collect();
        }
        let project = match facts.directory() {
            Some(_) => None,
            None => Some(described(facts, limits)),
        };
        let bundle_dir = facts.directory();
        let outcome = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| {
                            tracing::warn!("no runtime to wait for a process: {e}");
                        })?;
                    // A deployment that was cancelled does not keep its
                    // place until the child's time limit: the child is
                    // ended and the place is free.
                    let given_up = || facts.given_up();
                    Ok::<_, ()>(runtime.block_on(self.ask(
                        calls,
                        bundle_dir,
                        project.as_ref(),
                        limits,
                        &given_up,
                    )))
                })
                .join()
        });
        match outcome {
            Ok(Ok(answers)) => answers,
            Ok(Err(())) => cannot("the Hub could not wait for a process"),
            Err(_) => cannot("the Hub's wait for the evaluating process failed"),
        }
    }
}

impl Outside for OutsideChild {
    fn call(
        &self,
        call: &OutsideCall,
        facts: &dyn BundleFacts,
        limits: &Limits,
    ) -> Result<OutsideAnswer, Error> {
        self.wait(std::slice::from_ref(call), facts, limits)
            .pop()
            .unwrap_or_else(|| Err(self.busy(call)))
    }

    fn call_many(
        &self,
        calls: &[OutsideCall],
        facts: &dyn BundleFacts,
        limits: &Limits,
    ) -> Vec<Result<OutsideAnswer, Error>> {
        self.wait(calls, facts, limits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A program that stands in for the child: a shell script.
    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("child.sh");
        // The script is written under another name and copied by another
        // process. Were it written here, a test on another thread that
        // starts a child at that moment would hold the open file for a
        // while, and running the script would fail as "text file busy".
        let text = dir.join("child.sh.text");
        std::fs::write(&text, format!("#!/bin/sh\n{body}\n")).unwrap();
        let _ = std::fs::remove_file(&path);
        let copied = std::process::Command::new("/bin/cp")
            .arg(&text)
            .arg(&path)
            .status()
            .unwrap();
        assert!(copied.success());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_child_that_does_not_end_is_stopped_at_the_hard_time_limit() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("still-running");
        // The child ignores its input and would run for a minute, then
        // leave a file behind.
        let program = script(
            dir.path(),
            &format!("/bin/sleep 60\n/usr/bin/touch {}", marker.display()),
        );
        let checker = Checker::new(program);
        let started = std::time::Instant::now();
        let outcome = runtime().block_on(checker.run_child(b"{}", Duration::from_millis(300)));
        assert_eq!(outcome, Err(ChildFailure::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!marker.exists());
    }

    /// L1 (review of 6.1-H): every child is told the parent's hard time
    /// limit, so that it ends itself where the parent may not stop it
    /// (the real child doing so is shown in `operator_types.rs`).
    #[test]
    fn a_child_that_ended_itself_at_its_deadline_ran_out_of_time() {
        let status = std::process::ExitStatus::from_raw(i32::from(DEADLINE_EXIT_CODE as u8) << 8);
        assert_eq!(
            died(
                status,
                "openseat-hub eval-definition: the hard time limit passed, and the process ends itself"
            ),
            ChildFailure::TimedOut
        );
    }

    #[test]
    fn a_child_is_given_a_deadline_a_little_after_the_hard_time_limit() {
        let dir = tempfile::tempdir().unwrap();
        let asked = dir.path().join("asked.json");
        let checker = Checker::new(script(
            dir.path(),
            &format!("/bin/cat > {}\necho '{{}}'", asked.display()),
        ));
        let limits = Limits {
            eval_timeout: Duration::from_millis(500),
            eval_memory: 1 << 20,
            max_file: 1 << 20,
        };
        let limit = Duration::from_secs(7);
        let _: serde_json::Value = runtime()
            .block_on(
                checker
                    .program
                    .evaluate(ChildRequest::empty(false), &limits, limit),
            )
            .unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&asked).unwrap()).unwrap();
        assert_eq!(written["deadline_ms"], 9_000, "{written}");
        let files = [NewFile {
            file_name: "a.star".to_owned(),
            source: String::new(),
        }];
        let _ = runtime().block_on(checker.program.load_stream(
            &files,
            &limits,
            Duration::from_secs(3),
            false,
        ));
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&asked).unwrap()).unwrap();
        assert_eq!(written["deadline_ms"], 5_000, "{written}");
    }

    #[test]
    fn a_child_that_ends_badly_or_cannot_start_is_a_failure_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let checker = Checker::new(script(dir.path(), "exit 3"));
        let outcome = runtime().block_on(checker.run_child(b"{}", Duration::from_secs(10)));
        assert!(
            matches!(&outcome, Err(ChildFailure::Broken(why)) if why.contains("without a result")),
            "{outcome:?}"
        );
        let checker = Checker::new(dir.path().join("absent"));
        let outcome = runtime().block_on(checker.run_child(b"{}", Duration::from_secs(10)));
        assert!(
            matches!(&outcome, Err(ChildFailure::Broken(why)) if why.contains("could not be started")),
            "{outcome:?}"
        );
    }

    #[test]
    fn the_child_gets_nothing_of_the_hub_s_environment() {
        let dir = tempfile::tempdir().unwrap();
        // The stand-in prints its environment and its directory.
        let checker = Checker::new(script(dir.path(), "/usr/bin/env\necho \"cwd=$(pwd)\""));
        let output = runtime()
            .block_on(checker.run_child(b"{}", Duration::from_secs(10)))
            .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("cwd=/\n"), "{text}");
        for line in text.lines() {
            let name = line.split('=').next().unwrap_or_default();
            // What a shell sets for itself; nothing the test process has.
            assert!(
                ["PWD", "SHLVL", "_", "cwd", "OLDPWD"].contains(&name),
                "the child has `{line}`"
            );
        }
    }

    #[test]
    fn what_is_not_a_result_becomes_an_error_of_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let checker = Checker::new(script(dir.path(), "echo not json"));
        let setting = CheckSetting {
            builtin: Vec::new(),
            space_kinds: BTreeMap::new(),
            platform: Platform::default(),
            limits: Limits::default(),
        };
        let request = CheckRequest {
            source: "x".into(),
            file: None,
            project: None,
        };
        let result = runtime().block_on(checker.check(request, setting, true));
        assert!(result.declaration.is_none());
        assert!(
            result.errors[0].message.contains("could not be evaluated"),
            "{:?}",
            result.errors
        );
    }

    fn setting() -> CheckSetting {
        CheckSetting {
            builtin: Vec::new(),
            space_kinds: BTreeMap::new(),
            platform: Platform::default(),
            limits: Limits::default(),
        }
    }

    fn request() -> CheckRequest {
        CheckRequest {
            source: "x".into(),
            file: None,
            project: None,
        }
    }

    #[test]
    fn where_limits_cannot_be_set_a_check_is_refused_unless_the_configuration_allows_it() {
        let dir = tempfile::tempdir().unwrap();
        // The stand-in fails as a probe, and leaves a file when it is
        // asked to evaluate.
        let ran = dir.path().join("evaluated");
        let program = script(
            dir.path(),
            &format!(
                "if [ \"$2\" = --probe ]; then exit 1; fi\n/usr/bin/touch {}\necho '{{\"errors\":[]}}'",
                ran.display()
            ),
        );
        let checker = Checker::new(program);
        let runtime = runtime();
        assert!(!runtime.block_on(checker.limits_available()));
        let refused = runtime.block_on(checker.check(request(), setting(), false));
        assert!(
            refused.errors[0].message.contains("the check is refused"),
            "{:?}",
            refused.errors
        );
        assert!(
            refused.errors[0]
                .message
                .contains("content_types.check_without_limits"),
            "{:?}",
            refused.errors
        );
        assert!(!ran.exists(), "nothing was evaluated");
        let allowed = runtime.block_on(checker.check(request(), setting(), true));
        assert!(allowed.errors.is_empty(), "{:?}", allowed.errors);
        assert!(ran.exists());
        // The operator's own files are still tried in a child.
        assert_eq!(
            runtime.block_on(checker.vet("a.star", "x", &Limits::default())),
            Ok(())
        );
    }

    #[test]
    fn a_probe_that_could_not_be_started_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let checker = Checker::new(dir.path().join("child.sh"));
        let runtime = runtime();
        assert!(!runtime.block_on(checker.limits_available()));
        // The program appears: what the first attempt found is not kept.
        script(dir.path(), "exit 0");
        assert!(runtime.block_on(checker.limits_available()));
        // An answer, once given, is kept.
        script(dir.path(), "exit 1");
        assert!(runtime.block_on(checker.limits_available()));
    }

    #[test]
    fn a_child_that_writes_more_than_a_result_may_be_is_stopped_and_said_to_be_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let checker = Checker::new(script(dir.path(), "exec /usr/bin/yes"));
        let started = std::time::Instant::now();
        let outcome = runtime().block_on(checker.run_child(b"{}", Duration::from_secs(60)));
        assert_eq!(outcome, Err(ChildFailure::TooLarge));
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(
            ChildFailure::TooLarge
                .message(Duration::from_secs(1))
                .contains("larger than 16 MiB")
        );
    }

    #[test]
    fn how_a_child_ended_decides_what_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime();
        let cases: [(&str, ChildFailure); 4] = [
            (
                "echo \"thread 'x' has overflowed its stack\" >&2; kill -ABRT $$",
                ChildFailure::Stack,
            ),
            ("kill -SEGV $$", ChildFailure::Stack),
            (
                "echo 'memory allocation of 16000000000 bytes failed' >&2; kill -ABRT $$",
                ChildFailure::Memory,
            ),
            ("kill -KILL $$", ChildFailure::Memory),
        ];
        for (body, expected) in cases {
            let checker = Checker::new(script(dir.path(), body));
            let outcome = runtime.block_on(checker.run_child(b"{}", Duration::from_secs(10)));
            assert_eq!(outcome, Err(expected), "{body}");
        }
        let stack = ChildFailure::Stack.message(Duration::from_secs(1));
        assert!(
            stack.contains("used up its stack") && !stack.contains("memory"),
            "{stack}"
        );
        let memory = ChildFailure::Memory.message(Duration::from_secs(1));
        assert!(memory.contains("larger than the memory"), "{memory}");
    }

    #[test]
    fn few_checks_wait_for_their_turn_and_a_further_one_is_told_to_come_back() {
        let dir = tempfile::tempdir().unwrap();
        // Each check takes a second.
        let program = script(
            dir.path(),
            "if [ \"$2\" = --probe ]; then exit 0; fi\n/bin/sleep 1\necho '{\"errors\":[]}'",
        );
        let checker = std::sync::Arc::new(Checker::new(program));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let results = runtime.block_on(async {
            assert!(checker.limits_available().await);
            let mut tasks = Vec::new();
            for _ in 0..(MAX_WAITING + 6) {
                let checker = std::sync::Arc::clone(&checker);
                tasks.push(tokio::spawn(async move {
                    checker.check(request(), setting(), false).await
                }));
            }
            let mut results = Vec::new();
            for task in tasks {
                results.push(task.await.unwrap());
            }
            results
        });
        let refused = results
            .iter()
            .filter(|r| {
                r.errors
                    .first()
                    .is_some_and(|e| e.message.contains("try again in a minute"))
            })
            .count();
        let done = results.iter().filter(|r| r.errors.is_empty()).count();
        // One runs and at most `MAX_WAITING` wait; the others are sent
        // away at once, and each that was let in gets its result.
        assert_eq!(done + refused, results.len(), "{results:?}");
        assert!(refused >= 5, "{refused} of {} were refused", results.len());
        assert!((1..=MAX_WAITING + 1).contains(&done), "{done} were done");
    }

    #[test]
    fn the_time_limit_follows_the_evaluation_limit() {
        let limits = Limits {
            eval_timeout: Duration::from_secs(2),
            ..Limits::default()
        };
        assert_eq!(Checker::time_limit(&limits), Duration::from_secs(13));
    }

    #[test]
    fn what_goes_to_one_child_is_split_by_size_and_nothing_is_left_out() {
        assert_eq!(batches(&[], 10), Vec::<std::ops::Range<usize>>::new());
        assert_eq!(batches(&[3, 3, 3], 10), vec![0..3]);
        assert_eq!(batches(&[6, 6, 6], 10), vec![0..1, 1..2, 2..3]);
        assert_eq!(batches(&[4, 4, 4, 4, 1], 8), vec![0..2, 2..4, 4..5]);
        // One item larger than the most still goes, alone.
        assert_eq!(batches(&[2, 50, 2, 2], 10), vec![0..1, 1..2, 2..4]);
        // Sixty definitions of the largest size a detection may meet do
        // not go to one child: each run is within what a child reads.
        let sizes = vec![512 * 1024; 60];
        let runs = batches(&sizes, MAX_BATCH_BYTES);
        assert!(runs.len() > 1);
        let mut seen = 0;
        for run in runs {
            assert_eq!(run.start, seen);
            seen = run.end;
            let bytes: usize = sizes[run].iter().sum();
            assert!(bytes <= MAX_BATCH_BYTES);
            assert!((bytes as u64) < MAX_MESSAGE_BYTES);
        }
        assert_eq!(seen, 60);
    }

    fn new_files(count: usize) -> Vec<NewFile> {
        (0..count)
            .map(|n| NewFile {
                file_name: format!("type-{n}.star"),
                source: "x".to_owned(),
            })
            .collect()
    }

    #[test]
    fn a_file_at_which_the_child_stops_answering_is_refused_after_the_time_of_one_file_and_the_others_load()
     {
        let dir = tempfile::tempdir().unwrap();
        // The stand-in answers for one file and then hangs.
        let program = script(
            dir.path(),
            "if [ \"$2\" = --probe ]; then exit 0; fi\n/bin/cat >/dev/null\necho null\nexec /bin/sleep 60",
        );
        let checker = Checker::new(program);
        let started = std::time::Instant::now();
        let results = runtime().block_on(checker.vet_many_within(
            &new_files(4),
            &Limits::default(),
            Duration::from_millis(400),
        ));
        // The first child answers for the first file and hangs at the
        // second; a second child answers for the third and hangs at the
        // fourth.
        assert_eq!(results.len(), 4);
        assert_eq!(results[0], Ok(()));
        assert!(
            matches!(&results[1], Err((why, None)) if why.contains("did not finish")),
            "{results:?}"
        );
        assert_eq!(results[2], Ok(()));
        assert!(results[3].is_err(), "{results:?}");
        // Two waits of the time of one file, not a time that grows with
        // the number of files.
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_file_at_which_the_child_ends_is_the_one_refused() {
        let dir = tempfile::tempdir().unwrap();
        let program = script(
            dir.path(),
            "if [ \"$2\" = --probe ]; then exit 0; fi\n/bin/cat >/dev/null\necho null\necho null\nkill -SEGV $$",
        );
        let checker = Checker::new(program);
        let results = runtime().block_on(checker.vet_many(&new_files(4), &Limits::default()));
        assert_eq!(results.len(), 4);
        assert_eq!(results[0], Ok(()));
        assert_eq!(results[1], Ok(()));
        assert!(
            matches!(&results[2], Err((why, None)) if why.contains("used up its stack")),
            "{results:?}"
        );
        // A new child took the one that was left.
        assert_eq!(results[3], Ok(()));
    }

    fn outside_call(work: openseat_content::OutsideWork) -> OutsideCall {
        OutsideCall {
            content_type: "slow".to_owned(),
            file_name: "slow.star".to_owned(),
            source: "x".to_owned(),
            work,
        }
    }

    #[test]
    fn detections_that_take_all_their_places_do_not_keep_a_plan_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let started_marks = dir.path().join("started");
        std::fs::create_dir(&started_marks).unwrap();
        // Every child takes two seconds and leaves a mark when it starts.
        let program = script(
            dir.path(),
            &format!(
                "if [ \"$2\" = --probe ]; then exit 0; fi\n/usr/bin/touch {}/$$\n/bin/cat >/dev/null\n/bin/sleep 2\necho null",
                started_marks.display()
            ),
        );
        let outside = OutsideChild {
            program: Arc::new(Program {
                path: program,
                may_limit: tokio::sync::Mutex::new(None),
            }),
            plans: Slots::new(MAX_OUTSIDE_PLANS),
            detects: Slots::new(MAX_OUTSIDE_DETECTS),
            max_wait: Duration::from_millis(300),
        };
        let facts = DetectRequest::default().into_facts();
        let limits = Limits::default();
        let detect = outside_call(openseat_content::OutsideWork::Detect);
        let plan = outside_call(openseat_content::OutsideWork::Plan {
            runtime: Default::default(),
            space: openseat_content::SpaceInfo {
                name: "api".into(),
                base_path: String::new(),
                ..Default::default()
            },
            platform: Platform::default(),
        });
        std::thread::scope(|scope| {
            // More detections than there are places for them.
            let detections: Vec<_> = (0..MAX_OUTSIDE_DETECTS + 3)
                .map(|_| scope.spawn(|| outside.call(&detect, &facts, &limits)))
                .collect();
            std::thread::sleep(Duration::from_millis(100));
            let started = std::time::Instant::now();
            let planned = outside.call(&plan, &facts, &limits).unwrap_err();
            // The plan had a place at once: it was evaluated (and the
            // stand-in's answer is not one), not sent away.
            assert!(planned.message.contains("wrote no answer"), "{planned:?}");
            assert!(started.elapsed() < Duration::from_secs(8));
            let outcomes: Vec<_> = detections
                .into_iter()
                .map(|d| d.join().unwrap().unwrap_err())
                .collect();
            let sent_away = outcomes
                .iter()
                .filter(|e| e.message.contains("was evaluating other definitions"))
                .count();
            assert_eq!(sent_away, 3, "{outcomes:?}");
            assert!(
                outcomes.iter().all(|e| e.code == ErrorCode::PlanScriptLimit
                    || e.message.contains("wrote no answer")),
                "{outcomes:?}"
            );
        });
        // A call that was sent away started nothing: one child per
        // detection that had a place, and one for the plan.
        let children = std::fs::read_dir(&started_marks).unwrap().count();
        assert_eq!(children, MAX_OUTSIDE_DETECTS + 1);
    }
    /// Facts that can be given up, as those of a deployment's bundle.
    struct Abandonable {
        facts: openseat_types::api::content_types::DetectFacts,
        given_up: std::sync::atomic::AtomicBool,
    }

    impl BundleFacts for Abandonable {
        fn files(&self) -> &[openseat_types::ports::FileEntry] {
            self.facts.files()
        }

        fn read(&self, path: &str, max_bytes: u64) -> Option<Vec<u8>> {
            self.facts.read(path, max_bytes)
        }

        fn given_up(&self) -> bool {
            self.given_up.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn a_plan_nobody_waits_for_any_more_ends_its_child_and_frees_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let started_marks = dir.path().join("started");
        std::fs::create_dir(&started_marks).unwrap();
        // Every child leaves a mark named by its process and would then
        // run for a minute, which is longer than its time limit.
        let program = script(
            dir.path(),
            &format!(
                "if [ \"$2\" = --probe ]; then exit 0; fi\n/usr/bin/touch {}/$$\nexec /bin/sleep 60",
                started_marks.display()
            ),
        );
        let outside = OutsideChild {
            program: Arc::new(Program {
                path: program,
                may_limit: tokio::sync::Mutex::new(None),
            }),
            plans: Slots::new(MAX_OUTSIDE_PLANS),
            detects: Slots::new(MAX_OUTSIDE_DETECTS),
            max_wait: Duration::from_millis(300),
        };
        let facts = Abandonable {
            facts: DetectRequest::default().into_facts(),
            given_up: std::sync::atomic::AtomicBool::new(false),
        };
        let limits = Limits::default();
        assert!(Checker::time_limit(&limits) > Duration::from_secs(10));
        let plan = outside_call(openseat_content::OutsideWork::Plan {
            runtime: Default::default(),
            space: openseat_content::SpaceInfo {
                name: "api".into(),
                base_path: String::new(),
                ..Default::default()
            },
            platform: Platform::default(),
        });
        let marks = || -> Vec<String> {
            std::fs::read_dir(&started_marks)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        std::thread::scope(|scope| {
            // As many plans as there are places.
            let plans: Vec<_> = (0..MAX_OUTSIDE_PLANS)
                .map(|_| scope.spawn(|| outside.call(&plan, &facts, &limits)))
                .collect();
            let waited = std::time::Instant::now();
            while marks().len() < MAX_OUTSIDE_PLANS {
                assert!(waited.elapsed() < Duration::from_secs(10), "{:?}", marks());
                std::thread::sleep(Duration::from_millis(20));
            }
            // Every place is taken: a further deployment is sent away.
            let other = Abandonable {
                facts: DetectRequest::default().into_facts(),
                given_up: std::sync::atomic::AtomicBool::new(false),
            };
            let sent_away = outside.call(&plan, &other, &limits).unwrap_err();
            assert!(
                sent_away
                    .message
                    .contains("was evaluating other definitions"),
                "{sent_away:?}"
            );
            for pid in marks() {
                assert!(Path::new("/proc").join(&pid).exists(), "{pid}");
            }

            // The deployments are cancelled.
            let cancelled = std::time::Instant::now();
            facts.given_up.store(true, Ordering::SeqCst);
            for plan in plans {
                let error = plan.join().unwrap().unwrap_err();
                assert!(error.message.contains("was cancelled"), "{error:?}");
            }
            // Long before the children's time limit.
            assert!(cancelled.elapsed() < Duration::from_secs(5));
        });
        // No child is left, and every place is free again.
        let pids = marks();
        assert_eq!(pids.len(), MAX_OUTSIDE_PLANS);
        for pid in pids {
            assert!(!Path::new("/proc").join(&pid).exists(), "{pid}");
        }
        let places: Vec<_> = (0..MAX_OUTSIDE_PLANS)
            .map(|_| outside.plans.take(Duration::ZERO))
            .collect();
        assert!(places.iter().all(Option::is_some));
        // A plan that was given up before it had a place starts nothing.
        drop(places);
        let error = outside.call(&plan, &facts, &limits).unwrap_err();
        assert!(error.message.contains("was cancelled"), "{error:?}");
        assert_eq!(marks().len(), MAX_OUTSIDE_PLANS);
    }
}
