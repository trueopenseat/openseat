//! Runs of jobs as pods (stage 6, piece 6.2-A; design §7, C30, C31, C36,
//! C59).
//!
//! Each attempt of a run is an instance id, and so a pod and a row of the
//! remote kind's machine, kind `run`, which names the run. The pod is
//! started as every pod is (record first, compare, connect, push the
//! environment; §6) and runs the run's command once.
//!
//! *   **Directories** (§5): the Hub makes `runs/<run>/` and in it `work`
//!     (a copy of the bundle, with the file of the parameters) and
//!     `output`, and the agent's log directory `logs/runs/<instance>`,
//!     before the pod. Every attempt is a run id of its own (the runner's
//!     retries are new runs), so `runs/<run>/output` is the attempt's
//!     own; a run that is started again under the same id, after a start
//!     that left nothing running, has what the earlier start left removed
//!     first, once its pod is shown gone (C18), and is answered busy
//!     until it is. The chart's `subPathPattern` is not changed.
//! *   **The end** is the cluster's (C31): the exit code and the reason of
//!     the application's container, stored in the row before the pod is
//!     deleted. `run_timeout` is counted on the Hub's own clock from the
//!     container's reported start, `startup_timeout` from the row's
//!     `asked_at` while the start is not over, and the Hub ends the run at
//!     either; `activeDeadlineSeconds` is set as the backstop for a Hub
//!     that is gone, the time limit and the start timeout and a minute
//!     (C36), late by up to the runtime's pull time-out (C59). Why the Hub
//!     ended a pod is the row's reason, written before the pod is
//!     touched.
//! *   **The log**: the agent writes the workload's output to its own
//!     directory (C30), and the Hub carries it on to the run's log file
//!     at each look at the run, and wholly at its end.
//! *   **Finishing** (C30) starts only once the cluster reports the
//!     container terminated. The agent checks the output and lists its
//!     files; if it does not answer, a maintenance pod does the checks.
//!     The Hub then moves the pod's directory aside, copies it into its
//!     own tree under the no-follow rule, compares the copy with the
//!     agent's list, checks the copy by its own rules and makes it
//!     read-only, and writes the result to the row (and to a file of the
//!     run's directory, which no pod mounts) **before** it deletes the
//!     pod or any directory. A result that is written is given again.
//! *   **A Hub that restarts** takes a run over: the row is taken by the
//!     new process, its pod is looked for by `get`, and the run is
//!     followed to its end and finished. A row whose `asked_at` is unset
//!     was never asked of the cluster: `run_was_started` answers
//!     `Some(false)` and the runner queues the run again.
//! *   **The holder** of a run's row is its `member_id`, as for every
//!     other pod, and not empty as C32 says for runs: the machine fences
//!     every change of a row by its member and epoch (`change`, `take`,
//!     `is_mine`), and the backend sees no `runs.node_id` to hold a run
//!     by. Moving a run's holder to `runs.node_id` is piece 6.3-A's.
//! *   **A run is concluded only once its pod is shown gone** (C35,
//!     C71 (1)): a run the Hub ends is `Running` until a fresh `get`
//!     finds no pod of its own, and the reason written first is then its
//!     end.

use super::files::Removal;
use super::pod::Mount;
use super::tasks::{Ctx, RunPart, Task};
use crate::backend::RunRef;
use crate::error::{mark_not_started, mark_start_no_crash};
use crate::remote::cluster::{PodFailure, Terminated, Waiting, pod_name};
use crate::remote::machine::reason;
use crate::runs::{check_hub_copy, run_log};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, RunId};
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
use openseat_types::settings::Network;
use openseat_types::spec::{OutputTree, RunEnd, RunFinished, RunSpec, RunStatus};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Why the Hub ended a run's pod, as its row's reason: written before the
/// pod is touched, and read back as the run's end. Only `TIMED_OUT` is a
/// registered code (`run.timed_out`); the others are the row's words and
/// the log's, never shown as codes: the run's end says them in a
/// sentence.
pub mod why {
    use openseat_types::error::ErrorCode;
    /// The run passed its time limit on the Hub's clock (C31): the
    /// registered code of a run that timed out.
    pub const TIMED_OUT: &str = ErrorCode::RunTimedOut.as_str();
    /// The pod did not start the run within `startup_timeout` (C59).
    pub const START_TIMED_OUT: &str = "run.start_timed_out";
    /// Stored as the application's exit reason, in place of the
    /// cluster's, when the agent's mark says the moving deadline ended it
    /// (C36, piece 6.3-B).
    pub const DEADLINE_EXIT: &str = "openseat.deadline";
    /// The cluster evicted the pod for passing its own (storage) limits.
    pub const OVER_LIMIT: &str = "run.over_limit";
    /// The cluster ended the pod as a whole for another reason.
    pub const POD_FAILED: &str = "run.pod_failed";
}

/// The margin of the backstop beyond the time limit and the start timeout
/// (C36).
pub const BACKSTOP_MARGIN: Duration = Duration::from_secs(60);

/// How long `finish_run` waits for a run that is still going.
const FINISH_WAIT: Duration = Duration::from_secs(60);

/// How often the copy of an output is taken again when it differs from
/// the agent's list, and the pause between.
const TAKE_TRIES: u32 = 3;
const TAKE_PAUSE: Duration = Duration::from_secs(1);

/// The most bytes of the agent's log carried on to the run's log at one
/// look.
const LOG_STEP: usize = 1024 * 1024;

/// Entries a take allows beyond `limits.output_files`: the directories
/// the copy counts that the check does not refuse for.
const TAKE_SLACK: u64 = 16;

/// The names in a run's directory beside `work` and `output`: no pod
/// mounts them.
const TAKEN: &str = "taken";
const LEFT: &str = "left";
const FINISHED_FILE: &str = "finished.json";
/// The attempt whose directories `runs/<run>` holds: the instance id of
/// its start, written when they are made. An earlier attempt of the
/// same run never reads or removes what a later one made.
const ATTEMPT_FILE: &str = "attempt";
const LOG_READ_FILE: &str = "log-read";

/// `activeDeadlineSeconds` of a run's pod: its time limit, its start
/// timeout and a minute, in whole seconds rounded up (C36).
pub fn backstop_seconds(timeout: Duration, startup: Duration) -> u64 {
    let total = timeout
        .saturating_add(startup)
        .saturating_add(BACKSTOP_MARGIN);
    total.as_secs() + u64::from(total.subsec_nanos() > 0)
}

/// The text a run's row keeps as its spec hash (and its pod as its
/// annotation): the run and its time limit, which a Hub that takes the
/// run over counts by.
pub fn purpose(run: RunId, timeout: Duration) -> String {
    format!("run {run} timeout_ms {}", timeout.as_millis())
}

/// The time limit a row's spec hash names.
fn timeout_of(spec_hash: &str) -> Option<i64> {
    spec_hash
        .split_once(" timeout_ms ")
        .and_then(|(_, ms)| ms.trim().parse().ok())
}

/// Where the agent of a run's pod writes the run's log: a directory of
/// its own, mounted in the agent's container only (C30).
pub fn agent_log_dir(layout: &openseat_types::paths::Layout, instance: &InstanceId) -> PathBuf {
    layout.run_logs().join(instance.as_str())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn unavailable(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeUnavailable, message.into())
}

fn refused(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeRefused, message.into())
}

fn not_known(run: &RunRef) -> Error {
    Error::new(
        ErrorCode::RunLost,
        format!("the backend knows no run `{run}` under these ids"),
    )
}

/// The end an exit code and the cluster's reason give (C31).
pub fn end_of_exit(code: i64, reason: &str) -> RunStatus {
    if reason == why::DEADLINE_EXIT {
        return RunStatus::Ended {
            end: RunEnd::Deadline,
            exit_code: None,
        };
    }
    if reason == "OOMKilled" {
        return RunStatus::Ended {
            end: RunEnd::OomKilled,
            exit_code: None,
        };
    }
    let exit_code = i32::try_from(code).ok();
    RunStatus::Ended {
        end: if code == 0 {
            RunEnd::Success
        } else {
            RunEnd::Failed
        },
        exit_code,
    }
}

/// Whether the application's end is the kill of a pod's deadline
/// (`activeDeadlineSeconds`): ended by a signal (`SIGKILL`, or `SIGTERM`
/// in the grace), and not for its memory. An exit of its own, with any
/// code, is the application's end.
pub fn deadline_killed(t: &Terminated) -> bool {
    t.reason != "OOMKilled" && matches!(t.code, 137 | 143)
}

/// The end of a run whose row is closed and holds no result of its
/// finishing: the reason the Hub wrote first, then the exit the cluster
/// reported, then the reason the row was closed with.
/// The run a run's row is of; a row of kind `run` always names one.
fn run_of(row: &RemoteInstance) -> Result<RunId> {
    row.run_id
        .ok_or_else(|| crate::error::not_found("run", "the record of the run's pod names no run"))
}

pub fn end_of_closed(row: &RemoteInstance) -> RunStatus {
    let detail = row.reason_detail.clone().unwrap_or_default();
    let ended = |end| RunStatus::Ended {
        end,
        exit_code: None,
    };
    match row.reason.as_deref() {
        Some(why::TIMED_OUT) => return ended(RunEnd::TimedOut),
        // The cluster evicts a pod over its own limits for its storage
        // (a memory kill is the container's, `OOMKilled` or 137): a
        // failure, as the other kinds end a run whose disk ran over.
        Some(why::OVER_LIMIT) => return ended(RunEnd::Failed),
        Some(why::START_TIMED_OUT) => {
            return RunStatus::SetupFailed {
                message: start_timed_out_message(&detail),
            };
        }
        Some(why::POD_FAILED) => {
            return RunStatus::SetupFailed {
                message: pod_failed_message(&detail),
            };
        }
        // A stop that was asked: the end is the stop's, whatever the
        // workload answered to it.
        Some(reason::STOPPED) => return ended(RunEnd::Stopped),
        _ => {}
    }
    if let Some(code) = row.exit_code {
        return end_of_exit(code, row.exit_reason.as_deref().unwrap_or(""));
    }
    match row.reason.as_deref() {
        None | Some(reason::POD_GONE | reason::POD_EVICTED) => RunStatus::Lost,
        // A reason of the remote kind's machine (the start's): its code
        // is the machine's and the Hub's, and the sentence says it.
        Some(_) => RunStatus::SetupFailed {
            message: if detail.is_empty() {
                "the run's pod did not start".to_owned()
            } else {
                format!("the run's pod did not start: {detail}")
            },
        },
    }
}

/// What the user reads of a run whose pod did not start within the
/// start timeout; the row keeps `run.start_timed_out`.
fn start_timed_out_message(detail: &str) -> String {
    format!("the run's pod did not start within the start timeout: {detail}")
}

/// What the user reads of a run whose pod the cluster ended as a whole;
/// the row keeps `run.pod_failed`.
fn pod_failed_message(detail: &str) -> String {
    format!("the cluster ended the run's pod: {detail}")
}

/// The result of a finishing as a row keeps it.
fn finish_text(finished: &RunFinished) -> String {
    json!({ "what": "run", "run": finished }).to_string()
}

fn finish_read(text: &str) -> Option<RunFinished> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("what").and_then(serde_json::Value::as_str) != Some("run") {
        return None;
    }
    serde_json::from_value(value.get("run")?.clone()).ok()
}

/// What the agent said of a run's output.
enum Said {
    /// Checked: its counts, and its files when it listed them (C30).
    Listed {
        files: u64,
        bytes: u64,
        list: Option<Vec<(String, u64)>>,
    },
    /// Refused for what it holds, at a limit, or for want of room.
    Refused(OutputTree),
    /// No answer that says either: a maintenance pod is asked.
    NoAnswer(String),
}

impl Ctx<'_> {
    /// The row of the attempt `run` names, if it is this backend's row of
    /// that run.
    async fn run_row(&self, run: &RunRef) -> Result<Option<RemoteInstance>> {
        let cfg = self.remote.config();
        Ok(match self.remote.records().get(&run.instance_id).await? {
            Some(row)
                if row.backend == cfg.backend
                    && row.kind == RemoteKind::Run
                    && row.run_id == Some(run.run_id) =>
            {
                Some(row)
            }
            _ => None,
        })
    }

    /// The attempt whose directories `runs/<run>` holds, as written when
    /// they were made: `None` when nothing says (no directory, or one made
    /// before attempts were written).
    async fn attempt_of(&self, run: RunId) -> Option<String> {
        let (_, bytes) = self
            .volume()
            .ok()?
            .read_bytes(&self.layout.run_scratch(run), ATTEMPT_FILE, 0, 256)
            .await
            .ok()??;
        Some(String::from_utf8_lossy(&bytes).trim().to_owned())
    }

    /// Whether `runs/<run>` is another attempt's than `run`'s: one started
    /// later under the same run id.
    async fn dirs_are_another_attempts(&self, run: &RunRef) -> bool {
        self.attempt_of(run.run_id)
            .await
            .is_some_and(|attempt| attempt != run.instance_id.as_str())
    }

    /// Whether the run's directory is there, and this attempt's:
    /// `remove_run` removes it, and a run without one is removed (its row
    /// may outlive it until the closed rows are deleted).
    async fn run_dir_there(&self, run: &RunRef) -> Result<bool> {
        if self.dirs_are_another_attempts(run).await {
            return Ok(false);
        }
        self.run_dir_exists(run.run_id).await
    }

    async fn run_dir_exists(&self, run: RunId) -> Result<bool> {
        self.volume()?
            .is_there(&self.layout.run_scratch(run))
            .await
            .map_err(|e| self.volume_error("the run's directory cannot be looked at", &e))
    }

    fn startup_timeout(&self) -> Duration {
        self.remote.config().startup_timeout
    }

    /// The mounts of a run's pod (§5), from the paths of its spec; each
    /// must be where the volume has such a directory, and of the run's
    /// own space.
    fn run_mounts(&self, spec: &RunSpec) -> std::result::Result<Vec<Mount>, String> {
        let layout = self.layout;
        let own = spec.space_id.to_string();
        let run = spec.run_id.to_string();
        let names = |path: &Path| -> Option<Vec<String>> {
            path.strip_prefix(layout.data_dir())
                .ok()?
                .components()
                .map(|c| match c {
                    std::path::Component::Normal(n) => n.to_str().map(str::to_owned),
                    _ => None,
                })
                .collect()
        };
        let outside = |what: &str, path: &Path| {
            format!(
                "{what} {} is not where the volume has such a directory, or is another \
                 space's",
                path.display()
            )
        };
        let mut mounts = Vec::new();
        match names(&spec.bundle_path).as_deref() {
            Some([top, space, bundle]) if top == "bundles" && *space == own => {
                mounts.push(Mount::bundle(space, bundle, &spec.bundle_path));
            }
            _ => return Err(outside("the bundle", &spec.bundle_path)),
        }
        if let Some(env) = spec
            .env_path
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
        {
            match names(env).as_deref() {
                Some([top, key]) if top == "envs" => mounts.push(Mount::environment(key, env)),
                _ => return Err(outside("the environment", env)),
            }
        }
        match names(&spec.space_data_path).as_deref() {
            Some([top, space, data]) if top == "spaces" && *space == own && data == "data" => {
                mounts.push(Mount::space_data(space, &spec.space_data_path));
            }
            _ => return Err(outside("the space's data", &spec.space_data_path)),
        }
        // A run has a working copy and outputs only where its plan asks
        // for them (a script read in place has neither); where it has
        // them, they are where the layout puts them. The pod mounts both
        // directories either way: the Hub makes them for every run.
        let work = layout.run_work(spec.run_id);
        let output = layout.run_output(spec.run_id);
        if spec.work_path.as_deref().is_some_and(|p| p != work)
            || spec.output_path.as_deref().is_some_and(|p| p != output)
        {
            return Err(
                "a run of this kind has its working copy and its output where the Hub's \
                 layout puts them"
                    .to_owned(),
            );
        }
        mounts.push(Mount::run_work(&run, &work));
        mounts.push(Mount::run_output(&run, &output));
        let logs = agent_log_dir(layout, &spec.instance_id);
        mounts.push(Mount::run_log(spec.instance_id.as_str(), &logs));
        Ok(mounts)
    }

    /// Removes what earlier starts of `run` left, other attempts than
    /// `except`: their pods are ended and shown gone first (C18), then the
    /// run's directory goes. Busy while a pod is not shown gone.
    async fn clear_earlier(&self, run: RunId, except: &InstanceId) -> Result<()> {
        let cfg = self.remote.config();
        let rows = self
            .remote
            .records()
            .list(Some(&cfg.backend), false)
            .await?;
        let earlier: Vec<&RemoteInstance> = rows
            .iter()
            .filter(|r| r.kind == RemoteKind::Run && r.run_id == Some(run) && &r.id != except)
            .collect();
        for row in &earlier {
            if let Err(e) = self.end(&row.id).await {
                return Err(crate::error::busy(
                    crate::error::EARLIER_TRY,
                    format!(
                        "an earlier start of the run left a pod that is not shown gone: {}",
                        e.message
                    ),
                ));
            }
        }
        let attempt = earlier
            .last()
            .map(|row| (*row, u32::try_from(row.uid).unwrap_or(0)));
        self.remove_run_dirs(run, attempt).await.map_err(|e| {
            crate::error::busy(
                crate::error::EARLIER_TRY,
                format!(
                    "what an earlier start of the run left cannot be removed: {}",
                    e.message
                ),
            )
        })
    }

    /// Removes the run's directory and, with `instance`, the agent's log
    /// directory of that attempt. Where the Hub may not remove the
    /// working copy or the output, a maintenance pod empties it as the
    /// run's user (`uid`).
    async fn remove_run_dirs(
        &self,
        run: RunId,
        attempt: Option<(&RemoteInstance, u32)>,
    ) -> Result<()> {
        let volume = self.volume()?;
        let scratch = self.layout.run_scratch(run);
        let name = run.to_string();
        for (path, mount) in [
            (
                self.layout.run_work(run),
                Mount::run_work(&name, &self.layout.run_work(run)),
            ),
            (
                self.layout.run_output(run),
                Mount::run_output(&name, &self.layout.run_output(run)),
            ),
        ] {
            match attempt {
                Some((row, uid)) => {
                    self.remove_dir(row.space_id, &path, &mount, Some(uid), false)
                        .await?;
                }
                None => match volume.remove_tree(&path).await {
                    Ok(Removal::Gone) => {}
                    Ok(Removal::Denied(why)) => {
                        return Err(refused(super::kind::without_volume_paths(
                            &format!("a directory of the run cannot be removed: {why}"),
                            self.layout.data_dir(),
                        )));
                    }
                    Err(e) => {
                        return Err(
                            self.volume_error("a directory of the run cannot be removed", &e)
                        );
                    }
                },
            }
        }
        match volume.remove_tree(&scratch).await {
            Ok(Removal::Gone) => {}
            Ok(Removal::Denied(why)) => {
                return Err(refused(super::kind::without_volume_paths(
                    &format!("the run's directory cannot be removed: {why}"),
                    self.layout.data_dir(),
                )));
            }
            Err(e) => return Err(self.volume_error("the run's directory cannot be removed", &e)),
        }
        if let Some((row, _)) = attempt {
            let logs = agent_log_dir(self.layout, &row.id);
            if let Ok(Removal::Denied(why)) | Err(why) =
                volume.remove_tree(&logs).await.map_err(|e| e.to_string())
            {
                tracing::warn!(
                    run = %run,
                    "the agent's log directory of the run is left: {why}"
                );
            }
        }
        Ok(())
    }

    /// `start_run`: the run's directories, then its pod, up to the
    /// workload's first word.
    pub async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        let run = RunRef {
            run_id: spec.run_id,
            instance_id: spec.instance_id.clone(),
        };
        let mounts = self.run_mounts(&spec).map_err(|why| {
            tracing::warn!(run = %spec.run_id, "the run is refused: {why}");
            mark_not_started(Error::new(
                crate::remote::machine::reason_code(reason::VOLUME_MISMATCH),
                format!(
                    "{}: a directory of the run is not where the volume has such a directory, \
                     or is another space's",
                    reason::VOLUME_MISMATCH
                ),
            ))
        })?;
        if spec.command.is_empty() {
            return Err(mark_not_started(Error::new(
                ErrorCode::RunFailed,
                "the run's command is empty",
            )));
        }
        // As on the other kinds (`runs::prepare_scratch`): values for a
        // file of parameters need a working copy to be put in.
        if spec.work_path.is_none() && spec.params_file.is_some() {
            return Err(mark_not_started(Error::new(
                ErrorCode::RunFailed,
                "the run has values for a file of parameters but no working copy to put it in",
            )));
        }
        let turn = self.work.space(spec.space_id);
        if turn.is_being_removed() {
            return Err(mark_not_started(crate::error::busy(
                "space",
                "the run's space is being removed",
            )));
        }
        let _shared = turn.gate.clone().read_owned().await;
        if self
            .remote
            .records()
            .get(&spec.instance_id)
            .await
            .map_err(mark_not_started)?
            .is_some()
        {
            return Err(mark_not_started(Error::new(
                ErrorCode::RunFailed,
                format!("instance {} exists: an id is used once", spec.instance_id),
            )));
        }
        self.clear_earlier(spec.run_id, &spec.instance_id).await?;
        // The image and the user id before anything is made: a start
        // refused here leaves nothing behind.
        let (image, image_id) = self.run_image(&spec)?;
        let uid = self.run_uid(&spec).await?;
        if let Err(e) = self.make_run_dirs(&spec).await {
            let _ = self.remove_run_dirs(spec.run_id, None).await;
            let _ = self
                .volume()?
                .remove_tree(&agent_log_dir(self.layout, &spec.instance_id))
                .await;
            return Err(mark_not_started(e));
        }
        let timeout = spec.timeout.as_std();
        let task = Task {
            kind: super::pod::PodKind::Run,
            space: spec.space_id,
            uid,
            image,
            image_id,
            command: spec.command.clone(),
            env: spec.env.clone(),
            workdir: spec.workdir.clone(),
            mounts,
            log_dir: Some(agent_log_dir(self.layout, &spec.instance_id)),
            memory_bytes: spec.limits.memory.as_bytes(),
            cpu_millis: ((spec.limits.cpu * 1000.0).ceil() as u64).max(1),
            proxy_port: None,
            run: Some(RunPart {
                run_id: spec.run_id,
                version: spec.version_id,
                network_open: spec.network == Network::Allow,
                active_deadline_seconds: backstop_seconds(timeout, self.startup_timeout()),
                run_dir: self.layout.run_run_dir(&spec.instance_id),
            }),
            purpose: purpose(spec.run_id, timeout),
        };
        // The runner counts a run on its backend (C37): no room is taken
        // here.
        match self.start_with(spec.instance_id.clone(), &task, true).await {
            Ok(_held) => Ok(run),
            Err(error) => {
                let error = self.run_start_error(&spec.instance_id, error).await;
                // Answered as having made nothing: the runner removes
                // nothing after it, so the directories made above go now,
                // once no pod of the attempt can be there (C18): no row,
                // a row whose pod was never asked for, or a pod the row
                // never took (the cluster refused it, or admitted it
                // changed) that a fresh `get` does not find. A pod that
                // was admitted changed and deleted may still be there and
                // mount them; they stay, and the sweep of `runs/` removes
                // them later. An error of the `get` is never "gone". A pod
                // the row took (a pull that hung) keeps them for
                // `run_status` and `remove_run`.
                let no_pod = match self.remote.records().get(&spec.instance_id).await {
                    Ok(None) => true,
                    Ok(Some(row)) if row.asked_at.is_none() => true,
                    Ok(Some(row)) if row.pod_uid.is_some() => false,
                    Ok(Some(row)) => matches!(
                        self.remote.cluster().get(&pod_name(row.id.as_str())).await,
                        Ok(None)
                    ),
                    Err(_) => false,
                };
                if crate::error::refused_before_start(&error) && no_pod {
                    let _ = self.remove_run_dirs(spec.run_id, None).await;
                    if let Ok(volume) = self.volume() {
                        let _ = volume
                            .remove_tree(&agent_log_dir(self.layout, &spec.instance_id))
                            .await;
                    }
                }
                Err(error)
            }
        }
    }

    /// What a failed start answers: a row that is closed, or was never
    /// written, has no pod, and the start is answered as not made; any
    /// other may have one.
    async fn run_start_error(&self, id: &InstanceId, error: Error) -> Error {
        match self.remote.records().get(id).await {
            Ok(None) => mark_not_started(error),
            Ok(Some(row)) if row.state == RemoteState::Closed => mark_not_started(error),
            _ => mark_start_no_crash(error),
        }
    }

    /// The image a run's pod runs and the id it must report (C58, C70):
    /// on a cluster, an image a check pod examined; the tests' host pods
    /// have none.
    fn run_image(&self, spec: &RunSpec) -> Result<(String, Option<String>)> {
        if self.on.is_none() {
            return Ok((String::new(), None));
        }
        let refusal = |detail: String| {
            mark_not_started(Error::new(
                crate::remote::machine::reason_code(reason::IMAGE_MISSING),
                format!("{}: {detail}", reason::IMAGE_MISSING),
            ))
        };
        let Some(named) = spec.image.as_deref().filter(|i| !i.is_empty()) else {
            return Err(refusal(
                "the run names no image, and a pod runs in one".to_owned(),
            ));
        };
        let Some(examiner) = self.examiner else {
            return Err(refusal("the backend's images are not examined".to_owned()));
        };
        match examiner.images.reference_of(named) {
            Ok((reference, Some(id))) => Ok((reference, Some(id))),
            Ok((_, None)) => Err(refusal(
                "no check pod has examined the run's image on this backend, so its id is not \
                 known"
                    .to_owned(),
            )),
            Err(why) => Err(refusal(why)),
        }
    }

    /// The user id a run's pod runs as: its space's (C18); the Hub's own
    /// where pods are host processes.
    async fn run_uid(&self, spec: &RunSpec) -> Result<u32> {
        let Some(on) = self.on else {
            return Ok(rustix::process::getuid().as_raw());
        };
        let (first, last) = on.space_uids;
        on.records
            .allocate_container_uid(spec.space_id, first, last)
            .await
            .map_err(mark_not_started)?
            .ok_or_else(|| {
                mark_not_started(Error::new(
                    ErrorCode::BackendUidsExhausted,
                    format!("every user id of {first}-{last} is held by a space"),
                ))
            })
    }

    /// Makes the run's directories as the Hub makes every directory a pod
    /// mounts (C55): `runs/<run>`, its working copy (with the bundle and
    /// the parameters where the run has a copy), its output, and the
    /// agent's log directory.
    async fn make_run_dirs(&self, spec: &RunSpec) -> Result<()> {
        let volume = self.volume()?;
        let wrong =
            |e: std::io::Error| self.volume_error("the run's directories cannot be made", &e);
        let scratch = self.layout.run_scratch(spec.run_id);
        let work = self.layout.run_work(spec.run_id);
        self.make_dir(&scratch).await?;
        volume
            .write_file(
                &scratch,
                ATTEMPT_FILE,
                spec.instance_id.as_str().as_bytes().to_vec(),
            )
            .await
            .map_err(wrong)?;
        self.make_dir(&work).await?;
        // The copy of the bundle, for a run whose plan asks for one; else
        // the directory stays empty and the run reads the bundle in place.
        if spec.work_path.is_some() {
            volume
                .copy_bundle(&spec.bundle_path, &work, spec.params_file.clone())
                .await
                .map_err(wrong)?;
        }
        self.make_dir(&self.layout.run_output(spec.run_id)).await?;
        self.make_dir(&agent_log_dir(self.layout, &spec.instance_id))
            .await?;
        Ok(())
    }

    /// Carries what the agent wrote of the run's log since the last look
    /// on to the run's log file. One copy at a time for each run; where
    /// it got to is kept in the run's directory, which no pod mounts. A
    /// log the agent began anew (shorter than what was read) is read
    /// from its start.
    pub(super) async fn sync_run_log(&self, run: RunId, instance: &InstanceId) {
        let gate = super::tasks::lock(&self.work.run_logs)
            .entry(run)
            .or_default()
            .clone();
        let _one = gate.lock().await;
        if let Err(e) = self.sync_run_log_now(run, instance).await {
            tracing::debug!(run = %run, "the run's log is not brought up to date: {e}");
        }
    }

    async fn sync_run_log_now(&self, run: RunId, instance: &InstanceId) -> std::io::Result<()> {
        let volume = self
            .volume()
            .map_err(|e| std::io::Error::other(e.message))?;
        let scratch = self.layout.run_scratch(run);
        let read_at = match volume.read_bytes(&scratch, LOG_READ_FILE, 0, 64).await {
            Ok(Some((_, bytes))) => String::from_utf8_lossy(&bytes).trim().parse().unwrap_or(0),
            _ => 0u64,
        };
        let dir = agent_log_dir(self.layout, instance);
        let name = openseat_agent::logs::LOG_NAME;
        let mut at = read_at;
        let mut out = Vec::new();
        loop {
            let Some((len, chunk)) = volume.read_bytes(&dir, name, at, LOG_STEP).await? else {
                break;
            };
            if len < at {
                // Begun anew: from its start.
                at = 0;
                out.extend_from_slice(
                    b"(the agent's log of the run was begun anew; lines may be missing)\n",
                );
                continue;
            }
            if chunk.is_empty() {
                break;
            }
            at += chunk.len() as u64;
            out.extend_from_slice(&chunk);
            if out.len() >= 4 * LOG_STEP {
                break;
            }
        }
        if out.is_empty() && at == read_at {
            return Ok(());
        }
        let log = run_log(self.layout, run);
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            if let Some(parent) = log.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o640)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&log)?;
            file.write_all(&out)?;
            file.sync_data()
        })
        .await
        .map_err(std::io::Error::other)??;
        volume
            .write_file(&scratch, LOG_READ_FILE, at.to_string().into_bytes())
            .await
    }

    /// The result of the run's finishing, where it was written: in its
    /// row, or in the run's directory.
    async fn stored_finish(&self, row: &RemoteInstance) -> Option<RunFinished> {
        if let Some(found) = row.finish.as_deref().and_then(finish_read) {
            return Some(found);
        }
        let volume = self.volume().ok()?;
        let scratch = self.layout.run_scratch(row.run_id?);
        let (_, bytes) = volume
            .read_bytes(&scratch, FINISHED_FILE, 0, 1024 * 1024)
            .await
            .ok()??;
        finish_read(&String::from_utf8_lossy(&bytes))
    }

    /// The end of a run whose row is closed, once its pod is shown gone
    /// (C35): a pod that was deleted and is still there is deleted
    /// again, and the run is `Running` until a look shows it gone.
    async fn closed_end(&self, row: &RemoteInstance) -> Result<RunStatus> {
        if row.asked_at.is_some() && !matches!(self.remote.shown_gone(&row.id).await, Ok(true)) {
            let name = pod_name(row.id.as_str());
            if let Ok(Some(pod)) = self.remote.cluster().get(&name).await
                && !pod.deleting
            {
                let uid = row.pod_uid.clone().unwrap_or(pod.uid);
                let _ = self.remote.cluster().delete(&name, Some(&uid)).await;
            }
            return Ok(RunStatus::Running);
        }
        let closed = end_of_closed(row);
        // An end read from the stored exit, which the agent's mark may
        // say was the deadline's.
        match row.exit_code {
            Some(code) if closed == end_of_exit(code, row.exit_reason.as_deref().unwrap_or("")) => {
                self.stored_exit_end(row).await
            }
            _ => Ok(closed),
        }
    }

    /// The end the row's stored exit gives. The exit may have been stored
    /// with the cluster's reason before anything looked at the agent's
    /// mark (the machine stores it when the agent says the workload
    /// ended): an end by the stop's signal (143 or 137, not a memory
    /// kill) with the mark in place is the deadline's (C36); any other is
    /// the workload's own. A mark that cannot be read leaves the end
    /// unknown: an error, and nothing is concluded. One that can never be
    /// read (the agent's directory is gone) leaves the run `Lost`: the
    /// runner then goes by whether a deadline was armed for it.
    async fn stored_exit_end(&self, row: &RemoteInstance) -> Result<RunStatus> {
        let code = row.exit_code.unwrap_or(0);
        let reason = row.exit_reason.as_deref().unwrap_or("");
        if reason == why::DEADLINE_EXIT {
            return Ok(end_of_exit(code, reason));
        }
        Ok(match self.stored_by_deadline(row, code, reason).await? {
            Some(true) => end_of_exit(code, why::DEADLINE_EXIT),
            Some(false) => end_of_exit(code, reason),
            None => RunStatus::Lost,
        })
    }

    /// The exit reason to store for the application's end `t`: the
    /// cluster's, or [`why::DEADLINE_EXIT`] when the agent's mark says the
    /// moving deadline ended it (C36). An error when that cannot be told
    /// now; `None` when it never can be (the agent's directory is gone).
    async fn exit_reason<'t>(
        &self,
        row: &RemoteInstance,
        t: &'t Terminated,
    ) -> Result<Option<&'t str>> {
        Ok(self.ended_by_mark(row, t).await?.map(|by| {
            if by {
                why::DEADLINE_EXIT
            } else {
                t.reason.as_str()
            }
        }))
    }

    /// `run_status`: from the row and the pod, by the Hub's clock.
    pub async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        let Some(row) = self.run_row(run).await? else {
            return Ok(RunStatus::Lost);
        };
        if !self.run_dir_there(run).await? {
            return Ok(RunStatus::Lost);
        }
        self.sync_run_log(run.run_id, &row.id).await;
        if let Some(stored) = self.stored_finish(&row).await {
            return Ok(stored.status);
        }
        if row.state == RemoteState::Closed {
            return self.closed_end(&row).await;
        }
        // Taken over by this process where another held it (C36).
        let row = match self.remote.hold(&row.id).await {
            Ok(row) => row,
            Err(e) if e.code == ErrorCode::InstanceLost => {
                // Closed meanwhile, or another holder's.
                return match self.run_row(run).await? {
                    Some(row) if row.state == RemoteState::Closed => self.closed_end(&row).await,
                    _ => Err(unavailable(format!(
                        "the run is held by another Hub process: {}",
                        e.message
                    ))),
                };
            }
            Err(e) => return Err(e),
        };
        // Being ended for a reason the Hub wrote first: that reason is
        // the end, once the pod is shown gone (C35).
        if row.state == RemoteState::Stopping && row.reason.is_some() {
            let _ = self.remote.stop(&row.id, Duration::ZERO).await;
            return match self.run_row(run).await? {
                Some(now) if now.state == RemoteState::Closed => self.closed_end(&now).await,
                _ => Ok(RunStatus::Running),
            };
        }
        if row.exit_code.is_some() {
            return self.stored_exit_end(&row).await;
        }
        let pod = self
            .remote
            .cluster()
            .get(&pod_name(row.id.as_str()))
            .await
            .map_err(|e| unavailable(e.to_string()))?;
        let now = now_ms();
        let Some(pod) = pod else {
            let since = row.asked_at.unwrap_or(row.started_at);
            let grace = self.remote.config().no_pod_grace.as_millis() as i64;
            if row.state == RemoteState::Creating && row.pod_uid.is_none() && now - since <= grace {
                return Ok(RunStatus::Running);
            }
            // Positive evidence (C35): a fresh `get` finds no pod.
            return Ok(self
                .end_pod_for(
                    &row,
                    reason::POD_GONE,
                    "the run's pod is gone",
                    RunStatus::Lost,
                )
                .await);
        };
        let deadline = match &pod.failure {
            Some(PodFailure::Other(detail)) if detail.starts_with("DeadlineExceeded") => {
                Some(detail.clone())
            }
            _ => None,
        };
        // The application's own end decides first (C31): the agent's
        // container keeps the pod running after it, so the backstop may
        // end the pod of a run that had ended. Only an end that is the
        // deadline's kill, or none, is the backstop's.
        if let Some(t) = &pod.terminated
            && !deadline.as_ref().is_some_and(|_| deadline_killed(t))
        {
            // C31: stored before anything else is done with the pod.
            let Some(reason) = self.exit_reason(&row, t).await? else {
                // Whether the deadline ended it can never be told.
                return Ok(RunStatus::Lost);
            };
            self.remote.record_exit(&row.id, t.code, reason).await?;
            self.sync_run_log(run.run_id, &row.id).await;
            return Ok(end_of_exit(t.code, reason));
        }
        if let Some(detail) = &deadline {
            // The backstop ended it: its time limit is past.
            let timed_out = RunStatus::Ended {
                end: RunEnd::TimedOut,
                exit_code: None,
            };
            return Ok(self
                .end_pod_for(&row, why::TIMED_OUT, detail, timed_out)
                .await);
        }
        if let Some(failure) = &pod.failure {
            let detail = failure.detail().to_owned();
            return Ok(match failure {
                PodFailure::Evicted(_) => {
                    self.end_pod_for(&row, reason::POD_EVICTED, &detail, RunStatus::Lost)
                        .await
                }
                // An eviction for the pod's own storage (C73 (9): a
                // memory kill is the container's end, read above): a
                // failure of the run, as on the kinds whose disk ran over.
                PodFailure::OverOwnLimit(_) => {
                    let failed = RunStatus::Ended {
                        end: RunEnd::Failed,
                        exit_code: None,
                    };
                    self.end_pod_for(&row, why::OVER_LIMIT, &detail, failed)
                        .await
                }
                PodFailure::Runtime(_) | PodFailure::Other(_) => {
                    let failed = RunStatus::SetupFailed {
                        message: pod_failed_message(&detail),
                    };
                    self.end_pod_for(&row, why::POD_FAILED, &detail, failed)
                        .await
                }
            });
        }
        // The Hub's own clock (C31, C59): the time limit from the
        // container's start, the start timeout while it has not started.
        match pod.app_started_ms {
            Some(started) => {
                let limit = timeout_of(&row.spec_hash).unwrap_or(i64::MAX);
                if now.saturating_sub(started) > limit {
                    let timed_out = RunStatus::Ended {
                        end: RunEnd::TimedOut,
                        exit_code: None,
                    };
                    let detail = format!("the run passed its time limit of {limit} ms");
                    return Ok(self
                        .end_pod_for(&row, why::TIMED_OUT, &detail, timed_out)
                        .await);
                }
            }
            None => {
                let since = row.asked_at.unwrap_or(row.started_at);
                let limit = self.startup_timeout().as_millis() as i64;
                if now.saturating_sub(since) > limit {
                    let detail = match &pod.waiting {
                        Some(Waiting::ImagePull(m)) => format!("its image: {m}"),
                        Some(Waiting::Unschedulable(m)) => format!("it cannot be placed: {m}"),
                        Some(Waiting::Runtime(m) | Waiting::Volume(m)) => m.clone(),
                        None => "its container did not start".to_owned(),
                    };
                    let failed = RunStatus::SetupFailed {
                        message: start_timed_out_message(&detail),
                    };
                    return Ok(self
                        .end_pod_for(&row, why::START_TIMED_OUT, &detail, failed)
                        .await);
                }
            }
        }
        Ok(RunStatus::Running)
    }

    /// Ends the run's pod for `code`, written to its row first, and
    /// answers `status` once the pod is shown gone (C35, C71 (1)): until
    /// then the run is `Running`, since a pod that was deleted and is
    /// still there (in its grace, or on a node that does not answer) may
    /// still write, and a run concluded now could be started again beside
    /// it. The next look finds the row closed with the reason and the pod
    /// there, asks the delete again, and answers the stored end once the
    /// pod is gone.
    async fn end_pod_for(
        &self,
        row: &RemoteInstance,
        code: &'static str,
        detail: &str,
        status: RunStatus,
    ) -> RunStatus {
        let _ = self.remote.record_ending(&row.id, code, detail).await;
        if let Err(e) = self.remote.stop(&row.id, Duration::ZERO).await {
            tracing::warn!(
                instance = %row.id,
                "the run's pod is not deleted now ({}); it is deleted when the cluster answers",
                e.message
            );
        }
        if !matches!(self.remote.shown_gone(&row.id).await, Ok(true)) {
            return RunStatus::Running;
        }
        match self.remote.records().get(&row.id).await {
            // A row closed by another reason (a stop beside this) says the
            // end.
            Ok(Some(now))
                if now.state == RemoteState::Closed && now.reason.as_deref() != Some(code) =>
            {
                end_of_closed(&now)
            }
            _ => status,
        }
    }

    /// `stop_run`: a run that ended by itself keeps its end, and its pod
    /// for finishing; one that goes is stopped, its end the stop's.
    pub async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        let Some(row) = self.run_row(run).await? else {
            return Ok(());
        };
        if row.state == RemoteState::Closed || row.exit_code.is_some() || row.finish.is_some() {
            return Ok(());
        }
        if let Ok(Some(pod)) = self.remote.cluster().get(&pod_name(row.id.as_str())).await
            && let Some(t) = &pod.terminated
        {
            // An end that cannot be told yet is stored by a later look.
            if let Ok(Some(reason)) = self.exit_reason(&row, t).await {
                let _ = self.remote.record_exit(&row.id, t.code, reason).await;
            }
            return Ok(());
        }
        self.remote.stop(&row.id, grace).await
    }

    /// `run_was_started` (§7): from the row. No row, or one whose
    /// `asked_at` is unset, was never asked of the cluster.
    pub async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        match self.run_row(run).await {
            Ok(None) => Some(false),
            Ok(Some(row)) => Some(row.asked_at.is_some()),
            Err(_) => None,
        }
    }

    /// `remove_run`: the pod, shown gone, then the run's directories. A
    /// run that goes is not removed. The row stays until the closed rows
    /// are deleted; the run is removed once its directory is gone.
    pub async fn remove_run(&self, run: &RunRef) -> Result<()> {
        // A later attempt of the run made `runs/<run>` anew: nothing of it
        // is this attempt's to remove.
        let theirs = self.dirs_are_another_attempts(run).await;
        let Some(row) = self.run_row(run).await? else {
            // No row: no pod of this attempt was ever asked for (the row
            // is written first), and its directories, if any, are removed
            // by the run's id.
            if !theirs && self.run_dir_exists(run.run_id).await? {
                self.remove_run_dirs(run.run_id, None).await?;
            }
            super::tasks::lock(&self.work.run_logs).remove(&run.run_id);
            return Ok(());
        };
        // A row whose `asked_at` is unset was never asked of the
        // cluster: no pod of it runs, and the stop below closes it before
        // any start could ask.
        if row.state != RemoteState::Closed
            && row.asked_at.is_some()
            && row.exit_code.is_none()
            && row.finish.is_none()
            && self.run_status(run).await? == RunStatus::Running
        {
            return Err(crate::error::busy(
                "run",
                "the run is going; it is removed once it ended",
            ));
        }
        let turn = self.work.space(row.space_id);
        let _shared = turn.gate.clone().read_owned().await;
        self.end(&row.id).await?;
        if theirs {
            // This attempt's own: the agent's log of its pod.
            let logs = agent_log_dir(self.layout, &row.id);
            if let Ok(volume) = self.volume() {
                let _ = volume.remove_tree(&logs).await;
            }
            return Ok(());
        }
        let uid = u32::try_from(row.uid).unwrap_or(0);
        self.remove_run_dirs(run.run_id, Some((&row, uid))).await?;
        super::tasks::lock(&self.work.run_logs).remove(&run.run_id);
        Ok(())
    }

    /// `finish_run`: once the run ended, its output taken (C30) or
    /// removed, and the result written before the pod or any directory
    /// is deleted. A result that was written is given again.
    pub async fn finish_run(&self, run: &RunRef, keep: bool) -> Result<RunFinished> {
        let Some(row) = self.run_row(run).await? else {
            return Err(not_known(run));
        };
        if !self.run_dir_there(run).await? {
            return Err(not_known(run));
        }
        if let Some(stored) = self.stored_finish(&row).await {
            return Ok(self.given_again(stored).await);
        }
        let turn = self.work.space(row.space_id);
        let _shared = turn.gate.clone().read_owned().await;
        let until = tokio::time::Instant::now() + FINISH_WAIT;
        let mut status = self.run_status(run).await?;
        while status == RunStatus::Running {
            if tokio::time::Instant::now() >= until {
                return Err(Error::new(
                    ErrorCode::RunLost,
                    format!("run `{run}` is still running; a run is finished after it ended"),
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            status = self.run_status(run).await?;
        }
        let Some(row) = self.run_row(run).await? else {
            return Err(not_known(run));
        };
        if let Some(stored) = self.stored_finish(&row).await {
            return Ok(self.given_again(stored).await);
        }
        // The agent syncs its log once a second: what it still held is
        // waited for, and carried on.
        tokio::time::sleep(if self.on.is_some() {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(150)
        })
        .await;
        self.sync_run_log(run.run_id, &row.id).await;
        let succeeded = matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Success,
                ..
            }
        );
        let output = if keep && succeeded {
            self.take_output(&row).await?
        } else {
            OutputTree::None
        };
        let finished = RunFinished { status, output };
        self.record_run_finish(&row, &finished).await?;
        // The pod, shown gone, before its directories go.
        self.end(&row.id).await?;
        let volume = self.volume()?;
        let scratch = self.layout.run_scratch(run.run_id);
        let uid = u32::try_from(row.uid).unwrap_or(0);
        let name = run.run_id.to_string();
        if !matches!(finished.output, OutputTree::Accepted { .. }) {
            let output = self.layout.run_output(run.run_id);
            self.remove_dir(
                row.space_id,
                &output,
                &Mount::run_output(&name, &output),
                Some(uid),
                false,
            )
            .await?;
        }
        for aside in [LEFT, TAKEN] {
            if let Ok(Removal::Denied(why)) = volume.remove_tree(&scratch.join(aside)).await {
                tracing::warn!(run = %run.run_id, "`{aside}` of the run is left: {why}");
            }
        }
        let work = self.layout.run_work(run.run_id);
        self.remove_dir(
            row.space_id,
            &work,
            &Mount::run_work(&name, &work),
            Some(uid),
            false,
        )
        .await?;
        Ok(finished)
    }

    /// A stored result as it is given again. R1: an output recorded as
    /// taken was handed over when the runner moved it to its place;
    /// answering its old path again would have a restarted runner replace
    /// the published output with nothing.
    async fn given_again(&self, mut stored: RunFinished) -> RunFinished {
        if let OutputTree::Accepted { path, .. } = &stored.output {
            let path = path.clone();
            let gone = tokio::task::spawn_blocking(move || {
                matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            })
            .await
            .unwrap_or(false);
            if gone {
                stored.output = OutputTree::None;
            }
        }
        stored
    }

    /// Writes the result of the finishing, whole, before the pod or any
    /// directory is deleted (C30): into the row while it is open, and
    /// into the run's directory, which no pod mounts, in every case (a
    /// closed row takes no more writes).
    async fn record_run_finish(&self, row: &RemoteInstance, finished: &RunFinished) -> Result<()> {
        let text = finish_text(finished);
        if row.state != RemoteState::Closed {
            match self.remote.record_finish(&row.id, &text).await {
                Ok(_) => {}
                Err(e) if e.code == ErrorCode::InstanceLost => {}
                Err(e) => return Err(e),
            }
        }
        let scratch = self.layout.run_scratch(run_of(row)?);
        self.volume()?
            .write_file(&scratch, FINISHED_FILE, text.into_bytes())
            .await
            .map_err(|e| {
                self.volume_error("the result of the run's finishing cannot be written", &e)
            })
    }

    /// The run's output, taken by the Hub (C30): finished by the agent of
    /// the run's pod, or by a maintenance pod when it does not answer,
    /// moved aside, copied into the Hub's own tree and checked there; the
    /// copy is put in the output's place.
    async fn take_output(&self, row: &RemoteInstance) -> Result<OutputTree> {
        let run = run_of(row)?;
        let volume = self.volume()?;
        let scratch = self.layout.run_scratch(run);
        let output = self.layout.run_output(run);
        let left = scratch.join(LEFT);
        let taken = scratch.join(TAKEN);
        let limits = self.work.output_limits;
        let crossing = openseat_shim::Limits {
            max_bytes: limits.size,
            max_entries: limits.files.saturating_add(TAKE_SLACK),
            max_depth: openseat_shim::DEPTH_CEILING,
        };
        let there = |path: PathBuf| {
            let volume = volume.clone();
            async move { volume.is_there(&path).await }
        };
        let io = |e: std::io::Error| self.volume_error("the run's output cannot be taken", &e);
        // A pod's directory that was moved aside was finished before it
        // was (a Hub that stopped part way): copied without a list.
        let said = if there(left.clone()).await.map_err(io)? {
            None
        } else {
            let said = if row.state == RemoteState::Closed {
                Said::NoAnswer("the run's pod is gone".to_owned())
            } else {
                self.finish_output_by_agent(&row.id, &output, crossing)
                    .await
            };
            let listed = match said {
                Said::Listed { files, bytes, list } => {
                    self.work.hook(true, &row.id, &output);
                    Some((files, bytes, list))
                }
                Said::Refused(tree) => return Ok(tree),
                Said::NoAnswer(why) => {
                    tracing::warn!(
                        run = %run,
                        "the agent of the run's pod did not finish its output ({why}); a \
                         maintenance pod does"
                    );
                    // C30: no other pod mounts the tree while it is
                    // finished.
                    self.end(&row.id).await?;
                    if let Err(tree) = self
                        .finish_output_by_maintenance(row, &output, crossing)
                        .await?
                    {
                        return Ok(tree);
                    }
                    // A maintenance pod gives no counts.
                    None
                }
            };
            // Aside: the copy is made from where no pod looks.
            volume
                .rename_in(&scratch, "output", LEFT)
                .await
                .map_err(io)?;
            #[cfg(feature = "host-pod")]
            if self.work.crashes_at(super::tasks::Crash::AfterOutputAside) {
                return Err(unavailable(
                    "a test's crash after the output was moved aside",
                ));
            }
            listed
        };
        let mut tries = 0;
        loop {
            tries += 1;
            let copy = volume
                .take_tree(&left, &taken, crossing)
                .await
                .map_err(io)?;
            let (summary, files) = match copy {
                Ok(found) => found,
                Err(refusal) => {
                    let _ = volume.remove_tree(&taken).await;
                    let reason = format!("the run's output was refused: {refusal}");
                    return Ok(match refusal.kind {
                        openseat_shim::RefusalKind::Content => OutputTree::Refused { reason },
                        openseat_shim::RefusalKind::Limit => OutputTree::TooLarge { reason },
                        openseat_shim::RefusalKind::NoSpace => OutputTree::NoSpace {
                            reason: format!(
                                "the disk was full while the run's output was copied for the \
                                 Hub: {refusal}"
                            ),
                        },
                        openseat_shim::RefusalKind::Io => {
                            return Err(unavailable(super::kind::without_volume_paths(
                                &format!(
                                    "the run's output could not be copied for the Hub \
                                     ({refusal}); finishing the run again tries again"
                                ),
                                self.layout.data_dir(),
                            )));
                        }
                    });
                }
            };
            let same = match &said {
                None => true,
                Some((count, size, list)) => {
                    (summary.files, summary.bytes) == (*count, *size)
                        && list.as_ref().is_none_or(|list| {
                            let mut theirs = list.clone();
                            theirs.sort();
                            let mut ours: Vec<(String, u64)> =
                                files.iter().map(|f| (f.path.clone(), f.size)).collect();
                            ours.sort();
                            theirs == ours
                        })
                }
            };
            if same {
                break;
            }
            if tries >= TAKE_TRIES {
                let _ = volume.remove_tree(&taken).await;
                return Ok(OutputTree::Refused {
                    reason: "the run's output differs from what the agent listed when it \
                             finished it: it changed after the run ended"
                        .to_owned(),
                });
            }
            tokio::time::sleep(TAKE_PAUSE).await;
        }
        let checked = taken.clone();
        let tree = tokio::task::spawn_blocking(move || check_hub_copy(&checked, limits))
            .await
            .map_err(|e| unavailable(e.to_string()))?
            .map_err(|e| {
                unavailable(super::kind::without_volume_paths(
                    &format!(
                        "the Hub could not read its copy of the run's output ({e}); finishing \
                         the run again tries again"
                    ),
                    self.layout.data_dir(),
                ))
            })?;
        Ok(match tree {
            OutputTree::Accepted { size, files, .. } => {
                // A copy put in place by a Hub that stopped part way is
                // replaced by this one.
                if let Ok(Removal::Denied(why)) = volume.remove_tree(&output).await {
                    return Err(refused(format!(
                        "the run's output directory cannot be replaced: {why}"
                    )));
                }
                volume
                    .rename_in(&scratch, TAKEN, "output")
                    .await
                    .map_err(io)?;
                OutputTree::Accepted {
                    path: output,
                    size,
                    files,
                }
            }
            other => other,
        })
    }

    /// Asks the agent of the run's pod to finish its output (C30).
    async fn finish_output_by_agent(
        &self,
        pod: &InstanceId,
        output: &Path,
        limits: openseat_shim::Limits,
    ) -> Said {
        #[cfg(feature = "host-pod")]
        if self
            .work
            .agent_mute
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Said::NoAnswer("muted by the test".to_owned());
        }
        let ask = json!({
            "type": "finish",
            "what": "run",
            "path": output,
            "max_bytes": limits.max_bytes,
            "max_entries": limits.max_entries,
            "max_depth": limits.max_depth,
        });
        let answer = match self
            .remote
            .request(pod, ask, self.work.waits().finish.min(FINISH_WAIT))
            .await
        {
            Ok(answer) => answer,
            Err(e) => return Said::NoAnswer(e.message),
        };
        let text = |name: &str| answer.get(name).and_then(serde_json::Value::as_str);
        let number = |name: &str| answer.get(name).and_then(serde_json::Value::as_u64);
        match text("type") {
            Some("finished") => {
                let (Some(files), Some(bytes)) = (number("files"), number("bytes")) else {
                    return Said::NoAnswer("its answer has no counts".to_owned());
                };
                let list = answer.get("list").and_then(|l| l.as_array()).map(|list| {
                    list.iter()
                        .filter_map(|f| {
                            Some((
                                f.get("path")?.as_str()?.to_owned(),
                                f.get("size")?.as_u64()?,
                            ))
                        })
                        .collect::<Vec<_>>()
                });
                Said::Listed { files, bytes, list }
            }
            Some("error") if text("code") == Some(openseat_agent::proto::ERR_FINISH_FAILED) => {
                let message = text("message").unwrap_or("no reason given");
                let reason = format!("the run's output was refused: {message}");
                match text("refusal") {
                    Some("content") => Said::Refused(OutputTree::Refused { reason }),
                    Some("limit") => Said::Refused(OutputTree::TooLarge { reason }),
                    Some("no_space") => Said::Refused(OutputTree::NoSpace { reason }),
                    _ => Said::NoAnswer(message.to_owned()),
                }
            }
            _ => Said::NoAnswer("its answer is not one to `finish`".to_owned()),
        }
    }

    /// The finishing by a maintenance pod as the run's user, when the
    /// agent of the run's pod did not answer (C30). It mounts the run's
    /// output only.
    async fn finish_output_by_maintenance(
        &self,
        row: &RemoteInstance,
        output: &Path,
        limits: openseat_shim::Limits,
    ) -> Result<std::result::Result<(), OutputTree>> {
        let run = run_of(row)?.to_string();
        let words = [
            openseat_agent::maintain::FINISH_RUN.to_owned(),
            output.to_string_lossy().into_owned(),
            limits.max_bytes.to_string(),
            limits.max_entries.to_string(),
            limits.max_depth.to_string(),
        ];
        let uid = u32::try_from(row.uid).map_err(|_| refused("the run's user id is not one"))?;
        // The maintenance pod takes the run pod's place: the room the Hub
        // holds for the run covers it (C37), and only once the run's pod
        // is shown gone, so that the two never run, or mount the output,
        // at once (C30).
        if !matches!(self.remote.shown_gone(&row.id).await, Ok(true)) {
            return Err(crate::error::busy(
                "run",
                "the run's pod is not shown gone; its output is finished once it is",
            ));
        }
        let done = self
            .maintain_held(
                row.space_id,
                uid,
                Mount::run_output(&run, output),
                &words,
                None,
                true,
            )
            .await?;
        let status = done.status;
        self.end(&done.pod.id).await?;
        drop(done);
        let reason = |what: &str| {
            format!(
                "the run's output was refused: it breaks {what} of a run's output (checked by a \
                 maintenance pod)"
            )
        };
        Ok(match status {
            0 => Ok(()),
            code if code == i32::from(openseat_agent::maintain::STATUS_REFUSED) => {
                Err(OutputTree::Refused {
                    reason: reason("a rule"),
                })
            }
            code if code == i32::from(openseat_agent::maintain::STATUS_LIMIT) => {
                Err(OutputTree::TooLarge {
                    reason: reason("a limit"),
                })
            }
            code => {
                return Err(refused(format!(
                    "a maintenance pod could not finish the run's output (status {code})"
                )));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backstop_is_the_time_limit_the_start_timeout_and_a_minute() {
        assert_eq!(
            backstop_seconds(Duration::from_secs(120), Duration::from_secs(300)),
            480
        );
        assert_eq!(
            backstop_seconds(Duration::from_millis(1500), Duration::from_secs(1)),
            63
        );
    }

    #[test]
    fn a_rows_spec_hash_keeps_the_time_limit() {
        let run = RunId::new();
        let text = purpose(run, Duration::from_millis(2500));
        assert!(text.contains(&run.to_string()));
        assert_eq!(timeout_of(&text), Some(2500));
        assert_eq!(timeout_of("build x"), None);
    }

    #[test]
    fn the_end_is_read_from_the_exit_and_the_reasons() {
        assert_eq!(
            end_of_exit(0, "Completed"),
            RunStatus::Ended {
                end: RunEnd::Success,
                exit_code: Some(0)
            }
        );
        assert_eq!(
            end_of_exit(3, "Error"),
            RunStatus::Ended {
                end: RunEnd::Failed,
                exit_code: Some(3)
            }
        );
        assert_eq!(
            end_of_exit(137, "OOMKilled"),
            RunStatus::Ended {
                end: RunEnd::OomKilled,
                exit_code: None
            }
        );
    }

    fn closed(reason: &str, detail: &str) -> RemoteInstance {
        RemoteInstance {
            id: InstanceId::new(),
            backend: "k8s".to_owned(),
            member_id: "m".to_owned(),
            owner_name: "hub-0".to_owned(),
            owner_epoch: 1,
            kind: RemoteKind::Run,
            space_id: openseat_types::id::SpaceId::new(),
            version_id: openseat_types::id::VersionId::new(),
            spec_hash: purpose(RunId::new(), Duration::from_secs(60)),
            run_id: Some(RunId::new()),
            bound_user_id: None,
            uid: 100_007,
            nonce: "n".to_owned(),
            state: RemoteState::Closed,
            started_at: 1,
            asked_at: Some(2),
            pod_uid: Some("u".to_owned()),
            address: None,
            cert_fingerprint: None,
            image_id: None,
            trusted: Vec::new(),
            authority: None,
            exit_code: None,
            exit_reason: None,
            ended_at: Some(3),
            finish: None,
            reason: Some(reason.to_owned()),
            reason_detail: Some(detail.to_owned()),
            sent_pod: None,
        }
    }

    /// L4: the row's own words are never shown as codes; the run that
    /// timed out carries the registered code's word; an eviction for the
    /// pod's own storage is a failure, not a memory kill (L1).
    #[test]
    fn a_closed_rows_end_says_its_reason_in_a_sentence() {
        assert_eq!(why::TIMED_OUT, ErrorCode::RunTimedOut.as_str());
        assert_eq!(
            end_of_closed(&closed(why::TIMED_OUT, "")),
            RunStatus::Ended {
                end: RunEnd::TimedOut,
                exit_code: None
            }
        );
        assert_eq!(
            end_of_closed(&closed(why::OVER_LIMIT, "Evicted: storage")),
            RunStatus::Ended {
                end: RunEnd::Failed,
                exit_code: None
            }
        );
        for internal in [why::START_TIMED_OUT, why::POD_FAILED, reason::IMAGE_MISSING] {
            let RunStatus::SetupFailed { message } =
                end_of_closed(&closed(internal, "ErrImagePull: no answer"))
            else {
                panic!("{internal}");
            };
            assert!(!message.contains("run."), "{internal}: {message}");
            assert!(!message.contains("backend."), "{internal}: {message}");
            assert!(message.contains("ErrImagePull: no answer"), "{message}");
        }
    }

    #[test]
    fn a_deadlines_kill_is_told_from_the_applications_own_end() {
        let t = |code, reason: &str| Terminated {
            code,
            reason: reason.to_owned(),
            finished_ms: 0,
        };
        assert!(deadline_killed(&t(137, "Error")));
        assert!(deadline_killed(&t(143, "Error")));
        assert!(!deadline_killed(&t(0, "Completed")));
        assert!(!deadline_killed(&t(1, "Error")));
        assert!(!deadline_killed(&t(137, "OOMKilled")));
    }

    #[test]
    fn a_finish_is_read_back_as_written() {
        let finished = RunFinished {
            status: RunStatus::Ended {
                end: RunEnd::Success,
                exit_code: Some(0),
            },
            output: OutputTree::Accepted {
                path: PathBuf::from("/data/runs/x/output"),
                size: 18,
                files: 2,
            },
        };
        assert_eq!(finish_read(&finish_text(&finished)), Some(finished));
        assert_eq!(finish_read("{\"what\":\"environment\"}"), None);
    }
}
