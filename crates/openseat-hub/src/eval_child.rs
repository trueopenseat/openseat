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
//! hard time limit, whatever it is doing; and one runs at a time.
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
//! What the child inherits: nothing but its three pipes. The Hub opens
//! every file, socket and database with the close-on-exec flag: the
//! standard library, tokio, rustix (`OFlags::CLOEXEC` where this crate
//! opens a file itself) and SQLite all set it. Closing every descriptor
//! above 2 between `fork` and `exec` would need `pre_exec`, which is
//! `unsafe` and forbidden here. A test of this crate lists the
//! descriptors a child of a running Hub has.

use openseat_content::{CheckInput, Limits, Platform};
use openseat_types::api::content_types::{CheckError, CheckRequest, CheckResult, DetectRequest};
use rustix::process::{Resource, Rlimit, setrlimit};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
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

/// Makes this process the first one the kernel ends when memory runs
/// out, so that a definition that fills memory does not take the Hub
/// with it. A process may always raise its own score.
fn prefer_as_oom_victim() {
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
}

fn evaluate(request: &ChildRequest) -> CheckResult {
    let limits = Limits {
        eval_timeout: Duration::from_millis(request.eval_timeout_ms),
        eval_memory: request.eval_memory,
        max_file: request.max_file,
    };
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
    if request.set_limits {
        lower_limits(&request);
    }
    let result = evaluate(&request);
    let Ok(output) = serde_json::to_vec(&result) else {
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
}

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
    } else if status.signal() == Some(SIGXCPU) {
        ChildFailure::TimedOut
    } else {
        ChildFailure::Broken(format!(
            "the evaluating process ended without a result ({status})"
        ))
    }
}

/// Runs evaluations of texts that are new to the Hub, one at a time,
/// each in a child process.
pub struct Checker {
    program: PathBuf,
    turn: tokio::sync::Mutex<()>,
    /// Checks that wait for `turn`.
    waiting: AtomicUsize,
    /// Whether a child may lower its resource limits, once a child that
    /// tried has said so.
    may_limit: tokio::sync::Mutex<Option<bool>>,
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
            program: program.into(),
            turn: tokio::sync::Mutex::new(()),
            waiting: AtomicUsize::new(0),
            may_limit: tokio::sync::Mutex::new(None),
            loading: tokio::sync::Mutex::new(()),
        }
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

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.program);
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
    pub async fn limits_available(&self) -> bool {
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

    async fn run_child(&self, input: &[u8], limit: Duration) -> Result<Vec<u8>, ChildFailure> {
        let broken = |what: &str, e: &dyn std::fmt::Display| {
            ChildFailure::Broken(format!("the evaluating process {what} ({e})"))
        };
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
        let outcome = tokio::time::timeout(limit, work).await;
        match outcome {
            Err(_) => {
                let _ = child.kill().await;
                Err(ChildFailure::TimedOut)
            }
            Ok(Err(e)) => {
                let _ = child.kill().await;
                Err(broken("failed", &e))
            }
            Ok(Ok(None)) => {
                let _ = child.kill().await;
                Err(ChildFailure::TooLarge)
            }
            Ok(Ok(Some((status, output, said)))) => {
                if status.success() {
                    Ok(output)
                } else {
                    Err(died(status, &String::from_utf8_lossy(&said)))
                }
            }
        }
    }

    /// One evaluation in a child, when it is this one's turn.
    async fn evaluate(
        &self,
        mut request: ChildRequest,
        limits: &Limits,
    ) -> Result<CheckResult, ChildFailure> {
        let limit = Self::time_limit(limits);
        request.eval_timeout_ms =
            u64::try_from(limits.eval_timeout.as_millis()).unwrap_or(u64::MAX);
        request.eval_memory = limits.eval_memory;
        request.max_file = limits.max_file;
        request.cpu_seconds = limit.as_secs() + 1;
        let input = serde_json::to_vec(&request)
            .map_err(|e| ChildFailure::Broken(format!("the request could not be written ({e})")))?;
        let output = self.run_child(&input, limit).await?;
        serde_json::from_slice::<CheckResult>(&output).map_err(|e| {
            ChildFailure::Broken(format!("the evaluating process wrote no result ({e})"))
        })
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
            project: None,
            builtin: Vec::new(),
            space_kinds: BTreeMap::new(),
            platform: Platform::default(),
            eval_timeout_ms: 0,
            eval_memory: 0,
            max_file: 0,
            cpu_seconds: 0,
            set_limits,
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
            eval_timeout_ms: 0,
            eval_memory: 0,
            max_file: 0,
            cpu_seconds: 0,
            set_limits,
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
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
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
}
