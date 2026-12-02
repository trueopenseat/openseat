//! Checking a definition that came with a request, in a process of its
//! own.
//!
//! `POST /content-types/check` carries the text of a definition. The Hub
//! does not evaluate it in its own process: it starts itself again as
//! `openseat-hub eval-definition`, writes the request to the child's
//! standard input and reads the result from its standard output. The
//! child opens no database, no key and no socket. It has the evaluation
//! limits of `[content_types]`; the parent stops it after a hard time
//! limit, whatever it is doing; and one check runs at a time.
//!
//! Where the Hub's own sandbox lets a process lower its resource limits,
//! the child also limits its address space, its processor time and the
//! files it may open or write. The packaged service allows that. Whether
//! it is allowed is found out once, by a child that tries.

use openseat_content::{CheckInput, Limits, Platform};
use openseat_types::api::content_types::{CheckError, CheckRequest, CheckResult, DetectRequest};
use rustix::process::{Resource, Rlimit, setrlimit};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The name of the child's command, which is not listed in the help.
pub const COMMAND: &str = "eval-definition";

/// The most bytes read from the child, and by the child.
const MAX_MESSAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Address space the child may have beyond the evaluation's memory
/// limit: the program, its threads' stacks and the allocator's reserve.
const ADDRESS_SPACE_BASE: u64 = 1024 * 1024 * 1024;

/// What the parent writes to the child.
#[derive(Debug, Serialize, Deserialize)]
struct ChildRequest {
    file_name: String,
    source: String,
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
    let address_space = ADDRESS_SPACE_BASE.saturating_add(request.eval_memory.saturating_mul(4));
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
    /// The child could not be started, ended badly, or wrote something
    /// that is not a result.
    Broken(String),
}

/// Runs checks, one at a time, each in a child process.
pub struct Checker {
    program: PathBuf,
    turn: tokio::sync::Mutex<()>,
    /// Whether a child may lower its resource limits; found out once.
    may_limit: tokio::sync::OnceCell<bool>,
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
            may_limit: tokio::sync::OnceCell::new(),
        }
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
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    /// Whether a child may lower its own limits under the Hub's sandbox.
    async fn may_limit(&self) -> bool {
        *self
            .may_limit
            .get_or_init(|| async {
                let Ok(mut child) = self.command(&["--probe"]).spawn() else {
                    return false;
                };
                let allowed =
                    match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                        Ok(Ok(status)) => status.success(),
                        _ => {
                            let _ = child.kill().await;
                            false
                        }
                    };
                if !allowed {
                    tracing::warn!(
                        "a process of the Hub may not lower its resource limits here; checks \
                         of content types run with the evaluation limits and the time limit \
                         only. The packaged service allows `setrlimit`"
                    );
                }
                allowed
            })
            .await
    }

    async fn run_child(&self, input: &[u8], limit: Duration) -> Result<Vec<u8>, ChildFailure> {
        let broken = |what: &str, e: &dyn std::fmt::Display| {
            ChildFailure::Broken(format!("the checking process {what} ({e})"))
        };
        let mut child = self
            .command(&[])
            .spawn()
            .map_err(|e| broken("could not be started", &e))?;
        let mut stdin = child.stdin.take().expect("the child's input is piped");
        let mut stdout = child.stdout.take().expect("the child's output is piped");
        let work = async {
            // A child that ends early closes its input; what it says by
            // ending matters, not the failed write.
            let _ = stdin.write_all(input).await;
            drop(stdin);
            let mut output = Vec::new();
            (&mut stdout)
                .take(MAX_MESSAGE_BYTES)
                .read_to_end(&mut output)
                .await?;
            let status = child.wait().await?;
            Ok::<_, std::io::Error>((status, output))
        };
        match tokio::time::timeout(limit, work).await {
            Err(_) => {
                let _ = child.kill().await;
                Err(ChildFailure::TimedOut)
            }
            Ok(Err(e)) => {
                let _ = child.kill().await;
                Err(broken("failed", &e))
            }
            Ok(Ok((status, output))) => {
                if status.success() {
                    Ok(output)
                } else {
                    Err(broken("ended without a result", &status))
                }
            }
        }
    }

    /// Checks the definition of `request`. Never fails: what went wrong,
    /// with the definition or with the check itself, is in the result's
    /// errors.
    pub async fn check(&self, request: CheckRequest, setting: CheckSetting) -> CheckResult {
        let limit = Self::time_limit(&setting.limits);
        let failed = |message: String| CheckResult {
            errors: vec![CheckError {
                line: None,
                message,
            }],
            ..CheckResult::default()
        };
        // One at a time: a check may use a processor for its whole
        // limit.
        let _turn = self.turn.lock().await;
        let child_request = ChildRequest {
            file_name: request
                .file
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "definition.star".to_owned()),
            source: request.source,
            project: request.project,
            builtin: setting.builtin,
            space_kinds: setting.space_kinds,
            platform: setting.platform,
            eval_timeout_ms: u64::try_from(setting.limits.eval_timeout.as_millis())
                .unwrap_or(u64::MAX),
            eval_memory: setting.limits.eval_memory,
            max_file: setting.limits.max_file,
            cpu_seconds: limit.as_secs() + 1,
            set_limits: self.may_limit().await,
        };
        let Ok(input) = serde_json::to_vec(&child_request) else {
            return failed("the check could not be prepared".to_owned());
        };
        match self.run_child(&input, limit).await {
            Ok(output) => serde_json::from_slice::<CheckResult>(&output).unwrap_or_else(|e| {
                tracing::warn!("the checking process wrote no result: {e}");
                failed(
                    "the check could not be run: the checking process wrote no result. The \
                     Hub's log says more"
                        .to_owned(),
                )
            }),
            Err(ChildFailure::TimedOut) => failed(format!(
                "the check was stopped after {} s: the definition did not finish. A definition \
                 must answer within `content_types.eval_timeout`; look for a loop that does \
                 not end (plan.script_limit)",
                limit.as_secs()
            )),
            Err(ChildFailure::Broken(why)) => {
                tracing::warn!("a check of a content type could not be run: {why}");
                failed(format!(
                    "the check could not be run: {why}. If the definition builds a very large \
                     value, the checking process was ended for the memory it used \
                     (plan.script_limit)"
                ))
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
        let result = runtime().block_on(checker.check(request, setting));
        assert!(result.declaration.is_none());
        assert!(
            result.errors[0].message.contains("could not be run"),
            "{:?}",
            result.errors
        );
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
