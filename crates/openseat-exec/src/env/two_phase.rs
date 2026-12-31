//! What the builds in two phases have in common, those of Rust and of
//! Elixir: a fetch that reaches the allowed hosts through the build's proxy,
//! and then a compile with no network, in which the project's own code runs.
//!
//! The scratch directory, the proxy, the follower of the log and the report
//! are here. What is fetched, how it is compiled and what is handed over is
//! each kind's own.

use super::rust_cargo::{LeftOut, copy_source, walk_source};
use super::{BuildJob, BuildOutcome, BuildRunner, BuildSettings, Peak};
use crate::backend::{BoxFuture, EnvironmentSpec, LogSink};
use crate::build_proxy::{BuildProxy, BuildProxyConfig, ProxyReport};
use crate::logs;
use openseat_types::error::{Error, ErrorCode, Result};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// What the messages say of a kind of build.
pub(super) struct Kind {
    /// `Rust`.
    pub name: &'static str,
    /// The table of its limits: `builds.rust`.
    pub keys: &'static str,
    /// What the publisher can do for less memory, and for less disk.
    pub less_memory: &'static str,
    pub less_disk: &'static str,
}

/// The limits that a message names.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub timeout: Duration,
    pub memory: u64,
    pub disk: u64,
}

/// One build in two phases, on its way.
pub(super) struct TwoPhase<'a> {
    pub kind: &'a Kind,
    pub settings: &'a BuildSettings,
    pub spec: &'a EnvironmentSpec,
    pub env_dir: &'a Path,
    /// The scratch directory.
    pub build_dir: &'a Path,
    pub log_path: &'a Path,
    pub sink: &'a LogSink,
}

/// How the phases ended.
pub(super) struct Ended {
    pub outcome: BuildOutcome,
    /// What the proxy saw. Nothing, when the compile failed: it had none.
    pub report: ProxyReport,
    /// Where the log of the compile begins.
    mark: u64,
    /// When the compile began.
    since: Instant,
    peak: Peak,
}

/// What is known of a compile that succeeded.
pub(super) struct Compiled {
    /// What it wrote to the log.
    pub text: String,
    /// `1 min 12 s; peak scratch 1.5 GiB`.
    pub took: String,
}

impl TwoPhase<'_> {
    fn io(what: &str) -> impl Fn(std::io::Error) -> Error + '_ {
        move |e| super::io_error(what, &e)
    }

    /// A line of the Hub's own in the build's log.
    pub(super) fn log(&self, line: &str) -> Result<()> {
        logs::append_line(self.log_path, line).map_err(Self::io("cannot write the build log"))
    }

    /// Removes what an earlier build left, and makes the directories `dirs`
    /// of the scratch. Refuses a disk that is nearly full.
    pub(super) async fn prepare(&self, dirs: &[&Path], lease: &super::Lease) -> Result<()> {
        let (unfinished, old) = (self.env_dir.to_path_buf(), self.build_dir.to_path_buf());
        super::off_runtime(Some(lease), move || super::remove_tree(&unfinished))
            .await
            .map_err(Self::io("cannot remove an unfinished environment"))?;
        super::off_runtime(Some(lease), move || super::remove_tree(&old))
            .await
            .map_err(Self::io("cannot remove an old build directory"))?;
        for dir in dirs {
            std::fs::create_dir_all(dir).map_err(Self::io("cannot create the build directory"))?;
        }
        if let Some(parent) = self.env_dir.parent() {
            std::fs::create_dir_all(parent)
                .map_err(Self::io("cannot create the environments directory"))?;
        }
        // A nearly full disk is no place to begin: nothing is fetched on it.
        let (scratch_disk, env_disk) = (
            self.build_dir.to_path_buf(),
            self.env_dir.parent().unwrap_or(self.env_dir).to_path_buf(),
        );
        let full =
            blocking(move || super::disk_is_low(&scratch_disk) || super::disk_is_low(&env_disk))
                .await?;
        if full {
            return Err(self.kind.disk_low());
        }
        Ok(())
    }

    /// Copies the files of the bundle that were planned, and nothing else:
    /// their digest is still `planned`.
    pub(super) async fn copy(
        &self,
        bundle: &Path,
        left_out: LeftOut,
        into: &Path,
        planned: &str,
    ) -> Result<()> {
        let (from, into) = (bundle.to_path_buf(), into.to_path_buf());
        let copied = blocking(move || {
            let files = walk_source(&from, &left_out)?;
            copy_source(&from, &files, &into)
        })
        .await??;
        if copied != planned {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "the bundle changed after it was planned; deploy again",
            ));
        }
        Ok(())
    }

    /// Refuses a list of proxy ports with a privileged one.
    pub(super) fn check_proxy_ports(&self) -> Result<()> {
        match self
            .settings
            .proxy_ports
            .iter()
            .find(|p| **p < 1024 && **p != 443)
        {
            Some(port) => Err(Error::new(
                ErrorCode::RestorePackageBuildFailed,
                format!("the build's proxy may not allow the privileged port {port}"),
            )),
            None => Ok(()),
        }
    }

    /// The proxy of the fetch, where the runner's builds can reach it.
    pub(super) async fn start_proxy(&self, runner: &impl BuildRunner) -> Result<BuildProxy> {
        let allowed = self.settings.allowed_hosts.clone();
        let log = self.log_path.to_path_buf();
        match runner.proxy_socket(self.spec.build_id) {
            Some(socket) => BuildProxy::start_unix(allowed, log, socket).await,
            None => {
                BuildProxy::start_with(BuildProxyConfig {
                    allowed_hosts: allowed,
                    allowed_ports: self.settings.proxy_ports.clone(),
                    log,
                    connect_timeout: Duration::from_secs(30),
                })
                .await
            }
        }
        .map_err(Self::io("cannot start the build's proxy"))
    }

    /// Runs both phases, and stops the proxy between them. `fetched` is
    /// called with the time the fetch began, once the proxy is gone: it
    /// returns the line of the log about the fetch, and an error of it ends
    /// the build before the compile. The sink has heard the whole log when
    /// this returns.
    pub(super) async fn run<'f>(
        &self,
        runner: &impl BuildRunner,
        proxy: Option<BuildProxy>,
        mut fetch: Option<BuildJob>,
        mut compile: BuildJob,
        disk_limit: u64,
        fetched: impl FnOnce(Instant) -> BoxFuture<'f, Result<String>> + Send + 'f,
    ) -> Result<Ended> {
        let log_path = self.log_path;
        // Where the Hub measures the build itself (`process`), it counts the
        // scratch directory and the environment together against the limit; a
        // sandbox is measured by its helper.
        let peak = Peak::default();
        arm_disk_watch(
            fetch.iter_mut().chain(std::iter::once(&mut compile)),
            runner.sandboxed(),
            disk_limit,
            self.env_dir,
            &peak,
        );

        // The build writes to its log file; the sink hears it from there.
        let forwarded = Arc::new(AtomicU64::new(0));
        let follower = {
            let mut stream = logs::read(log_path, 0, true);
            let sink = self.sink.clone();
            let forwarded = Arc::clone(&forwarded);
            super::AbortOnDrop::spawn(async move {
                while let Some(line) = stream.next().await {
                    sink.line(&line.text);
                    forwarded.store(line.next_offset, Ordering::SeqCst);
                }
            })
        };

        let started = Instant::now();
        let proxy_cell = Arc::new(tokio::sync::Mutex::new(proxy));
        let report_cell: Arc<std::sync::Mutex<Option<ProxyReport>>> = Arc::default();
        // When the compile began, and where in the log.
        let compile_cell: Arc<std::sync::Mutex<(Option<Instant>, u64)>> = Arc::default();
        let close = {
            let (proxy_cell, report_cell) = (Arc::clone(&proxy_cell), Arc::clone(&report_cell));
            let compile_cell = Arc::clone(&compile_cell);
            let log_path = log_path.to_path_buf();
            Box::pin(async move {
                if let Some(proxy) = proxy_cell.lock().await.take() {
                    let report = proxy.stop().await;
                    *report_cell.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
                }
                compile_cell.lock().unwrap_or_else(|e| e.into_inner()).0 = Some(Instant::now());
                let line = fetched(started).await?;
                let _ = logs::append_line(&log_path, &line);
                let _ = logs::append_line(&log_path, "compile  network closed");
                compile_cell.lock().unwrap_or_else(|e| e.into_inner()).1 =
                    std::fs::metadata(&log_path).map_or(0, |m| m.len());
                Ok(())
            }) as BoxFuture<'_, Result<()>>
        };
        let outcome = runner.run_two_phases(fetch.as_ref(), &compile, close).await;
        // A fetch that failed never ran `close`: the proxy is stopped here.
        if let Some(proxy) = proxy_cell.lock().await.take() {
            let report = proxy.stop().await;
            *report_cell.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
        }
        follower.stop().await;
        let mut rest = logs::read(log_path, forwarded.load(Ordering::SeqCst), false);
        while let Some(line) = rest.next().await {
            self.sink.line(&line.text);
        }
        let outcome = outcome?;
        let of_compile = matches!(outcome, BuildOutcome::Failed { step, .. } if step > 0);
        let report = report_cell
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .filter(|_| !of_compile)
            .unwrap_or_default();
        let (since, mark) = *compile_cell.lock().unwrap_or_else(|e| e.into_inner());
        Ok(Ended {
            outcome,
            report,
            mark,
            since: since.unwrap_or(started),
            peak,
        })
    }

    /// What the log and the scratch say of a compile that has succeeded.
    pub(super) async fn compiled(
        &self,
        runner: &impl BuildRunner,
        ended: &Ended,
    ) -> Result<Compiled> {
        let (path, mark) = (self.log_path.to_path_buf(), ended.mark);
        let whole = blocking(move || std::fs::read_to_string(path).unwrap_or_default()).await?;
        let text = whole
            .get(usize::try_from(mark).unwrap_or(0)..)
            .unwrap_or_default()
            .to_owned();
        let secs = ended.since.elapsed().as_secs();
        // A sandboxed build's scratch is gone: its unit's helper removed it
        // with the hand-over.
        let scratch = if runner.sandboxed() {
            match reported_peak(&text) {
                Some(u64::MAX) => "; peak scratch unknown".to_owned(),
                Some(bytes) => format!("; peak scratch {}", gib(bytes)),
                None => String::new(),
            }
        } else {
            let scratch = self.build_dir.to_path_buf();
            let size = tokio::task::spawn_blocking(move || super::measure_tree(&scratch))
                .await
                .unwrap_or(0);
            // The largest figure of the measures during the build, and this
            // one.
            let most = size.max(ended.peak.0.load(Ordering::Relaxed));
            let shown = if most == u64::MAX {
                "unknown".to_owned()
            } else {
                gib(most)
            };
            format!("; peak scratch {shown}")
        };
        Ok(Compiled {
            text,
            took: format!("{} min {} s{scratch}", secs / 60, secs % 60),
        })
    }

    /// A line at the end of the build, after the follower has stopped.
    pub(super) fn say(&self, line: &str) -> Result<()> {
        self.log(line)?;
        self.sink.line(line);
        Ok(())
    }

    /// Writes the record and makes the environment read-only.
    pub(super) fn finish(&self, platform: &super::Platform) -> Result<()> {
        let record = super::EnvRecord {
            key: self.spec.key.clone(),
            kind: self.spec.kind,
            platform: platform.clone(),
            interpreter: self.spec.interpreter.clone(),
            private_space_id: self.spec.private_space_id,
            built_at: super::now_millis(),
        };
        super::finish(self.env_dir, &record).map_err(Self::io("cannot finish the environment"))
    }
}

impl Kind {
    /// The error of a build that was stopped for time, memory or disk. Each
    /// says which key to change.
    pub(super) fn stopped(&self, outcome: &BuildOutcome, limits: Limits) -> Error {
        let Kind {
            name,
            keys,
            less_memory,
            less_disk,
        } = self;
        match outcome {
            BuildOutcome::OutOfMemory { .. } => Error::new(
                ErrorCode::RestorePackageBuildFailed,
                format!(
                    "the {name} build ran out of memory ({keys}.memory, {}). {less_memory}, or ask the operator to raise the key",
                    gib(limits.memory)
                ),
            )
            .with_detail(serde_json::json!({ "cause": "out_of_memory" })),
            BuildOutcome::DiskLow { .. } => self.disk_low(),
            BuildOutcome::DiskLimit { .. } => Error::new(
                ErrorCode::RestoreDiskLimit,
                format!(
                    "the {name} build wrote more than {} ({keys}.disk). {less_disk}, or ask the operator to raise the key",
                    gib(limits.disk)
                ),
            ),
            _ => Error::new(
                ErrorCode::RestoreTimeout,
                format!(
                    "the {name} build did not finish within {} ({keys}.timeout). Raise the key, or look at the build log for what it was doing",
                    minutes(limits.timeout)
                ),
            ),
        }
    }

    /// The error of a disk with too little free space: the operator's.
    fn disk_low(&self) -> Error {
        Error::new(
            ErrorCode::RestoreDiskLow,
            format!(
                "the disk the {} build works on has too little free space (less than 1 GiB or 5 % of the disk, whichever is smaller), so the build was stopped or not begun. The operator frees space on the disk of the data directory",
                self.name
            ),
        )
        .with_detail(serde_json::json!({ "cause": "low_free_space" }))
    }
}

/// The error of a fetch whose proxy refused a host, naming each.
pub(super) fn denied(report: &ProxyReport) -> Option<Error> {
    if report.denied.is_empty() {
        return None;
    }
    let each = report
        .denied
        .iter()
        .map(|h| format!("`{h}`"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(
        Error::new(
            ErrorCode::RestoreRepositoryDenied,
            format!(
                "the build was refused a connection to {each} during the fetch; add it to `repositories.allowed_hosts`"
            ),
        )
        .with_detail(serde_json::json!({ "denied_hosts": report.denied })),
    )
}

/// The last lines of a build's log, for a message.
pub(super) fn last_lines(tail: &str) -> String {
    let last: Vec<&str> = tail.lines().rev().take(12).collect();
    last.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// Runs a small blocking job of the build off the runtime, as a call of the
/// Hub's file gate.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    openseat_types::shared::files::call(move || Ok(work()))
        .await
        .map_err(|e| super::io_error("a file call of the build failed", &e))
}

/// The largest size of the scratch, which the helper's watch writes into the
/// unit's output: the last such line counts.
///
/// It is for the log a person reads and nothing else. The build's own output
/// shares the file, so a line forged there can change a figure of the log;
/// nothing may decide on it (no limit, no key, no error).
pub(super) fn reported_peak(log: &str) -> Option<u64> {
    log.lines().rev().find_map(|line| {
        line.strip_prefix("openseat: peak scratch ")?
            .trim()
            .parse()
            .ok()
    })
}

/// Gives the jobs of a build the disk limit and the watch of the `process`
/// backend. A sandbox is measured by its helper, so its jobs get neither.
pub(super) fn arm_disk_watch<'a>(
    jobs: impl Iterator<Item = &'a mut BuildJob>,
    sandboxed: bool,
    limit: u64,
    env_dir: &Path,
    peak: &Peak,
) {
    if sandboxed {
        return;
    }
    let watch = super::DiskWatch::new(env_dir.to_path_buf(), peak.clone());
    for job in jobs {
        job.disk_limit = Some(limit);
        job.watch = Some(watch.clone());
    }
}

/// A limit in GiB as the messages say it.
pub(super) fn gib(bytes: u64) -> String {
    if bytes < (1 << 30) {
        format!("{} MiB", bytes >> 20)
    } else if bytes.is_multiple_of(1 << 30) {
        format!("{} GiB", bytes >> 30)
    } else {
        format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
    }
}

pub(super) fn mib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / (1024.0 * 1024.0))
}

/// A time limit as the messages say it.
fn minutes(limit: Duration) -> String {
    let secs = limit.as_secs();
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} minutes", secs / 60)
    } else {
        format!("{secs} seconds")
    }
}
