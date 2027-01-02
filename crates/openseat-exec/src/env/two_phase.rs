//! What the builds in two phases have in common, those of Rust and of
//! Elixir: a fetch that reaches the allowed hosts through the build's proxy,
//! and then a compile without the proxy, in which the project's own code runs.
//! A sandbox closes the network to it; on `process` nothing does.
//!
//! The scratch directory, the proxy, the follower of the log and the report
//! are here. What is fetched, how it is compiled and what is handed over is
//! each kind's own.

use super::rust_cargo::{LeftOut, copy_source, walk_source};
use super::{BuildJob, BuildOutcome, BuildRunner, BuildSettings, Lease, Peak};
use crate::backend::{BoxFuture, EnvironmentSpec, LogSink};
use crate::build_proxy::{BuildProxy, BuildProxyConfig, ProxyReport};
use crate::logs;
use openseat_types::error::{Error, ErrorCode, Result};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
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
    /// Whether a sandbox's log has a peak of its own for each command, of
    /// which the largest is the build's. Else the last one is.
    pub peak_of_each: bool,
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
    /// Where this build begins in the log: behind what an earlier try wrote,
    /// which the sink has heard.
    pub log_from: u64,
    pub sink: &'a LogSink,
    /// The key's lock, which this build holds.
    pub lease: &'a Lease,
}

/// How the phases ended.
pub(super) struct Ended {
    pub outcome: BuildOutcome,
    /// What the proxy saw. Nothing, when the compile failed: it had none.
    pub report: ProxyReport,
    /// Where the log of the compile begins, or that of the build when its
    /// fetch failed.
    mark: u64,
    /// When the compile began.
    since: Instant,
    peak: Peak,
}

impl Ended {
    /// The end of the log, as [`super::log_tail`], and nothing of it from
    /// before the compile.
    pub(super) fn tail(&self, log: &Path, bytes: u64) -> String {
        let len = std::fs::metadata(log).map_or(0, |m| m.len());
        super::log_tail(log, bytes.min(len.saturating_sub(self.mark)))
    }
}

/// What is known of a compile that succeeded.
pub(super) struct Compiled {
    /// How many lines of its log began as asked.
    pub lines: usize,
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
    pub(super) async fn prepare(&self, dirs: &[&Path]) -> Result<()> {
        let lease = self.lease;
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
        let copied = long(self.lease, move || {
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
        let config = BuildProxyConfig {
            allowed_hosts: self.settings.allowed_hosts.clone(),
            allowed_ports: self.settings.proxy_ports.clone(),
            log: self.log_path.to_path_buf(),
            connect_timeout: Duration::from_secs(30),
        };
        match runner.proxy_socket(self.spec.build_id) {
            Some(socket) => BuildProxy::start_unix_with(config, socket).await,
            None => BuildProxy::start_with(config).await,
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
        let followed = logs::FollowedBuild::start(log_path, self.log_from, self.sink);

        let started = Instant::now();
        let proxy_cell = Arc::new(tokio::sync::Mutex::new(proxy));
        let report_cell: Arc<std::sync::Mutex<Option<ProxyReport>>> = Arc::default();
        // When the compile began, and where in the log.
        let compile_cell = Arc::new(std::sync::Mutex::new((None, self.log_from)));
        let network = if runner.sandboxed() {
            "compile  network closed"
        } else {
            "compile  this backend does not close the network"
        };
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
                let _ = logs::append_line(&log_path, network);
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
        let head = followed.finish().await;
        let outcome = outcome?;
        let of_compile = matches!(outcome, BuildOutcome::Failed { step, .. } if step > 0);
        let report = report_cell
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .filter(|_| !of_compile)
            .unwrap_or_default();
        let (since, mark) = *compile_cell.lock().unwrap_or_else(|e| e.into_inner());
        // A cut moves what lies after the log's beginning.
        let mark = match head {
            Some(head) if mark > head => {
                let log_path = log_path.to_path_buf();
                long(self.lease, move || {
                    compile_after_a_cut(&log_path, head, network)
                })
                .await?
            }
            _ => mark,
        };
        Ok(Ended {
            outcome,
            report,
            mark,
            since: since.unwrap_or(started),
            peak,
        })
    }

    /// What the log and the scratch say of a compile that has succeeded.
    /// `counted` is the beginning of the lines of its log to count; without
    /// it, the log is read only for a figure that a sandbox wrote there.
    pub(super) async fn compiled(
        &self,
        runner: &impl BuildRunner,
        ended: &Ended,
        counted: Option<&'static str>,
    ) -> Result<Compiled> {
        let (path, mark) = (self.log_path.to_path_buf(), ended.mark);
        let largest = self.kind.peak_of_each;
        let seen = if counted.is_some() || runner.sandboxed() {
            long(self.lease, move || {
                look_through(&path, mark, counted.unwrap_or("\n"), largest).unwrap_or_default()
            })
            .await?
        } else {
            Seen::default()
        };
        let secs = ended.since.elapsed().as_secs();
        // A sandboxed build's scratch is gone: its unit's helper removed it
        // with the hand-over.
        let scratch = if runner.sandboxed() {
            match seen.peak {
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
            lines: seen.lines,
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
            ..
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
    let (ports, hosts): (Vec<&String>, Vec<&String>) =
        report.denied.iter().partition(|h| super::names_a_port(h));
    let mut said = Vec::new();
    for (names, advice) in [
        (hosts, "; add it to `repositories.allowed_hosts`".to_owned()),
        (ports, format!(": {}", super::ONLY_PORT_443)),
    ] {
        if !names.is_empty() {
            let each: Vec<String> = names.iter().map(|h| format!("`{h}`")).collect();
            said.push(format!(
                "the build was refused a connection to {} during the fetch{advice}",
                each.join(", ")
            ));
        }
    }
    Some(
        Error::new(ErrorCode::RestoreRepositoryDenied, said.join(". Also, "))
            .with_detail(serde_json::json!({ "denied_hosts": report.denied })),
    )
}

/// The last lines of a build's log, for a message.
pub(super) fn last_lines(tail: &str) -> String {
    let last: Vec<&str> = tail.lines().rev().take(12).collect();
    last.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// Runs a small blocking job of the build off the runtime, as a call of the
/// Hub's file gate: it is given up after a few seconds, so what copies,
/// walks a tree or reads a file of any size is [`long`].
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    openseat_types::shared::files::call(move || Ok(work()))
        .await
        .map_err(|e| super::io_error("a file call of the build failed", &e))
}

/// Runs long work of the build off the runtime: a tree copied or walked, a
/// large file read. It has no limit of time, as a call of the gate has.
///
/// The work holds the key's lock until it ends, also when the build is
/// dropped meanwhile: what it still writes is there before the scratch
/// directory is removed, and none of it after.
pub(super) async fn long<T: Send + 'static>(
    lease: &Lease,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let lease = lease.clone();
    openseat_types::shared::files::long(move || {
        let done = work();
        drop(lease);
        Ok(done)
    })
    .await
    .map_err(|e| super::io_error("a file call of the build failed", &e))
}

/// How much of a line of a build's log is looked at, in bytes. The project
/// writes the log: neither the file nor a line of it has a largest size.
const LOOKED_AT: usize = 4096;

/// Calls `see` with the beginning of each line of a log after `from` bytes,
/// without the line's end. It holds no more than one such beginning.
pub(super) fn for_each_line(
    path: &Path,
    from: u64,
    mut see: impl FnMut(&str),
) -> std::io::Result<()> {
    use std::io::{BufRead, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let mut line: Vec<u8> = Vec::with_capacity(LOOKED_AT);
    let mut begun = false;
    let mut end = |line: &mut Vec<u8>| {
        see(String::from_utf8_lossy(line).trim_end_matches('\r'));
        line.clear();
    };
    loop {
        let piece = reader.fill_buf()?;
        if piece.is_empty() {
            if begun {
                end(&mut line);
            }
            return Ok(());
        }
        let at = piece.iter().position(|b| *b == b'\n');
        let part = &piece[..at.unwrap_or(piece.len())];
        line.extend_from_slice(&part[..part.len().min(LOOKED_AT - line.len())]);
        let used = part.len() + usize::from(at.is_some());
        reader.consume(used);
        begun = at.is_none();
        if at.is_some() {
            end(&mut line);
        }
    }
}

/// Where the compile's output begins behind the beginning of a log that was
/// cut at `head`: after the last line `network`, which the Hub writes before
/// it, or, when that was left out, after the line about the cut. The project's
/// own code can write that line too, and hides only its own output with it.
/// The end of the log if it cannot be read.
fn compile_after_a_cut(path: &Path, head: u64, network: &str) -> u64 {
    use std::io::{Read, Seek, SeekFrom};
    let end = std::fs::metadata(path).map_or(head, |meta| meta.len());
    let most = logs::BUILD_ENDS.whole - logs::BUILD_ENDS.head;
    let mut text = Vec::new();
    let read = std::fs::File::open(path).and_then(|mut file| {
        file.seek(SeekFrom::Start(head))?;
        file.take(most).read_to_end(&mut text)
    });
    if read.is_err() {
        return end;
    }
    let (mut at, mut cut, mut begins) = (head, None, None);
    for line in text.split_inclusive(|b| *b == b'\n') {
        at += line.len() as u64;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if line == network.as_bytes() {
            begins = Some(at);
        } else if line == logs::LEFT_OUT.as_bytes() {
            cut = cut.or(Some(at));
        }
    }
    begins.or(cut).unwrap_or(end)
}

/// What a compile's log says.
#[derive(Debug, Default)]
struct Seen {
    lines: usize,
    peak: Option<u64>,
}

/// Counts the lines after `from` bytes that begin with `counted`, spaces
/// aside, and finds the size of the scratch that was written there: the
/// last one, or the `largest`.
fn look_through(path: &Path, from: u64, counted: &str, largest: bool) -> std::io::Result<Seen> {
    let mut seen = Seen::default();
    for_each_line(path, from, |line| {
        if line.trim_start().starts_with(counted) {
            seen.lines += 1;
        }
        seen.peak = match reported_peak(line) {
            Some(peak) if largest => seen.peak.max(Some(peak)),
            Some(peak) => Some(peak),
            None => seen.peak,
        };
    })?;
    Ok(seen)
}

/// How the line begins that the helper's watch writes when its command has
/// ended.
pub(super) const PEAK_LINE: &str = "openseat: peak scratch ";

/// The largest size of the scratch, which the helper's watch writes into the
/// unit's output: the last such line counts.
///
/// It is for the log a person reads and nothing else. The build's own output
/// shares the file, so a line forged there can change a figure of the log;
/// nothing may decide on it (no limit, no key, no error).
pub(super) fn reported_peak(log: &str) -> Option<u64> {
    log.lines()
        .rev()
        .find_map(|line| line.strip_prefix(PEAK_LINE)?.trim().parse().ok())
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

/// A build that is cut off, for the tests of both kinds.
#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::env::{BuildStep, EnvBuilder, LocalRunner};
    use std::path::PathBuf;

    /// Where a build is cut off.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::env) enum Cut {
        Copy,
        Fetch,
        Between,
        Compile,
        /// Not a cancel: the runner itself panics.
        Panic,
    }

    /// A runner that gets as far as `at` and no further.
    struct Stops {
        at: Cut,
        reached: Arc<tokio::sync::Notify>,
    }

    impl Stops {
        /// A command that writes into the scratch until it is killed.
        async fn write_on(&self, job: &BuildJob) -> Result<BuildOutcome> {
            let mut job = job.clone();
            job.steps = vec![BuildStep {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "i=0; while :; do i=$((i+1)); mkdir -p d/$i; : > d/$i/f; done".into(),
                ],
            }];
            let first = job.workdir.join("d/20/f");
            tokio::select! {
                ended = LocalRunner.run(&job) => ended,
                () = async {
                    while !first.exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    self.reached.notify_one();
                    std::future::pending().await
                } => unreachable!(),
            }
        }
    }

    impl BuildRunner for Stops {
        async fn run(&self, _: &BuildJob) -> Result<BuildOutcome> {
            panic!("a build in two phases calls the other method")
        }

        async fn run_two_phases(
            &self,
            fetch: Option<&BuildJob>,
            compile: &BuildJob,
            close: BoxFuture<'_, Result<()>>,
        ) -> Result<BuildOutcome> {
            if self.at == Cut::Fetch {
                return self.write_on(fetch.expect("a fetch")).await;
            }
            close.await?;
            match self.at {
                Cut::Compile => self.write_on(compile).await,
                Cut::Panic => panic!("the runner's own fault"),
                _ => {
                    self.reached.notify_one();
                    std::future::pending().await
                }
            }
        }
    }

    fn holds_something(dir: &Path) -> bool {
        std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
    }

    /// Starts the build of `spec`, cuts it off at `at`, and checks that its
    /// scratch directory goes and does not come back.
    pub(in crate::env) async fn leaves_no_scratch(
        builder: EnvBuilder,
        spec: EnvironmentSpec,
        at: Cut,
    ) {
        let scratch: PathBuf = builder.layout.build(spec.build_id);
        let reached = Arc::new(tokio::sync::Notify::new());
        let runner = Stops {
            at,
            reached: Arc::clone(&reached),
        };
        let build =
            tokio::spawn(async move { builder.prepare(spec, LogSink::discard(), &runner).await });
        let limit = Duration::from_secs(20);
        match at {
            Cut::Panic => {}
            Cut::Copy => {
                let project = scratch.join("project");
                let since = Instant::now();
                while !holds_something(&project) {
                    assert!(since.elapsed() < limit, "no copy was begun");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            _ => tokio::time::timeout(limit, reached.notified())
                .await
                .expect("the build did not get there"),
        }
        if at != Cut::Panic {
            assert!(scratch.exists());
            build.abort();
        }
        let ended = build.await.unwrap_err();
        assert_eq!(ended.is_panic(), at == Cut::Panic, "{at:?}: {ended}");
        let since = Instant::now();
        while scratch.exists() {
            assert!(since.elapsed() < limit, "{at:?}: the scratch was left");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert!(!scratch.exists(), "{at:?}: the scratch came back");
        }
    }

    /// A copy goes on after its build was dropped. Until it ends, nobody has
    /// the key's lock, under which the scratch directory is removed.
    #[tokio::test]
    async fn work_of_a_dropped_build_keeps_the_keys_lock_to_its_end() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let (begun, has_begun) = std::sync::mpsc::channel();
        let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
        {
            let lease = Lease::take(&lock).await;
            let mut work = std::pin::pin!(long(&lease, move || {
                begun.send(()).unwrap();
                let _ = may_go_on.recv();
            }));
            let waited = tokio::time::timeout(Duration::from_millis(50), work.as_mut()).await;
            assert!(waited.is_err());
            has_begun.recv_timeout(Duration::from_secs(20)).unwrap();
        }
        assert!(lock.try_lock().is_err(), "the work goes on");
        go_on.send(()).unwrap();
        let _held = tokio::time::timeout(Duration::from_secs(20), lock.lock())
            .await
            .expect("the lock is let go at the end of the work");
    }

    /// A runner whose fetch writes more than the log keeps.
    struct LoudFetch {
        /// How many lines the compile writes before it fails.
        compile: usize,
        /// Whether the log is cut before the compile begins.
        cut_first: bool,
    }

    impl BuildRunner for LoudFetch {
        async fn run(&self, _: &BuildJob) -> Result<BuildOutcome> {
            panic!("a build in two phases calls the other method")
        }

        async fn run_two_phases(
            &self,
            _: Option<&BuildJob>,
            compile: &BuildJob,
            close: BoxFuture<'_, Result<()>>,
        ) -> Result<BuildOutcome> {
            let fetched = "of the fetch\n".repeat((20 << 20) / 13);
            logs::append_line(&compile.log, &fetched).unwrap();
            let size = || std::fs::metadata(&compile.log).unwrap().len();
            let since = Instant::now();
            while self.cut_first && size() > logs::BUILD_ENDS.whole {
                assert!(since.elapsed() < Duration::from_secs(20), "no cut");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            close.await?;
            let compiled = "of the compile\n".repeat(self.compile);
            logs::append_line(&compile.log, &format!("{compiled}error: the last line")).unwrap();
            Ok(BuildOutcome::Failed {
                step: 1,
                code: Some(1),
            })
        }
    }

    /// The end of the compile's output holds nothing of the fetch's, also
    /// when the log was cut before the compile, during it or after it.
    #[tokio::test]
    async fn the_output_of_the_fetch_is_not_the_compiles_after_a_cut() {
        for (compile, cut_first) in [(1, true), (1, false), (300_000, true), (300_000, false)] {
            let dir = tempfile::tempdir().unwrap();
            let log_path = dir.path().join("log");
            let settings = BuildSettings::default();
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            let lease = Lease::take(&lock).await;
            let sink = LogSink::discard();
            let spec = EnvironmentSpec {
                key: "a".repeat(64),
                kind: crate::env::EnvKind::ElixirMix,
                lockfile: dir.path().join("mix.lock"),
                interpreter: crate::backend::Interpreter {
                    version: String::new(),
                    path: PathBuf::new(),
                },
                build_id: openseat_types::id::BuildId::new(),
                space_id: openseat_types::id::SpaceId::new(),
                private_space_id: None,
                steps: Vec::new(),
                bundle: None,
                image: None,
                before_replacing: None,
                taking_up: None,
                rust: None,
                prebuilt: None,
                elixir: None,
            };
            let phases = TwoPhase {
                kind: &crate::env::elixir_mix::ELIXIR,
                settings: &settings,
                spec: &spec,
                env_dir: dir.path(),
                build_dir: dir.path(),
                log_path: &log_path,
                log_from: 0,
                sink: &sink,
                lease: &lease,
            };
            let job = BuildJob {
                build_id: spec.build_id,
                kind: spec.kind,
                environment_key: spec.key.clone(),
                interpreter: PathBuf::new(),
                proxy_port: 0,
                steps: Vec::new(),
                env: Default::default(),
                workdir: dir.path().to_path_buf(),
                log: log_path.clone(),
                timeout: Duration::from_secs(60),
                extra: Vec::new(),
                bundle: None,
                disk_limit: None,
                watch: None,
                cache: None,
                rust: None,
                elixir: None,
            };
            let runner = LoudFetch { compile, cut_first };
            let ended = phases
                .run(&runner, None, None, job, u64::MAX, |_| {
                    Box::pin(async { Ok("fetch    done".to_owned()) })
                })
                .await
                .unwrap();
            let tail = ended.tail(&log_path, 1 << 20);
            let what = format!("{compile} lines, cut first: {cut_first}");
            assert!(tail.ends_with("error: the last line\n"), "{what}");
            assert!(!tail.contains("of the fetch"), "{what}");
            assert!(tail.contains("of the compile"), "{what}");
        }
    }

    /// A project's log may have any size and lines of any length.
    #[test]
    fn a_log_is_looked_through_in_pieces() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let mut log = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        let before = b"   Compiling not counted\nopenseat: peak scratch 9\n";
        log.write_all(before).unwrap();
        log.write_all(b"   Compiling a v1\r\nCompiling b v1\nCompilingc\n")
            .unwrap();
        // One line of 64 MiB, with the words in the middle of it, and bytes
        // that are no text.
        let piece = vec![b'x'; 1 << 20];
        for n in 0..64 {
            log.write_all(&piece).unwrap();
            if n == 30 {
                log.write_all(b"Compiling d \xff\xfe").unwrap();
            }
        }
        log.write_all(b"\nopenseat: peak scratch 77 \nopenseat: peak scratch no\n")
            .unwrap();
        for _ in 0..300_000 {
            log.write_all(b"  Compiling e v1\n").unwrap();
        }
        log.write_all(b"Compiling f, with no end").unwrap();
        log.flush().unwrap();
        let mark = before.len() as u64;
        let mut longest = 0;
        for_each_line(&path, mark, |line| longest = longest.max(line.len())).unwrap();
        assert_eq!(longest, LOOKED_AT);
        let seen = look_through(&path, mark, "Compiling ", false).unwrap();
        assert_eq!(seen.lines, 300_003);
        assert_eq!(seen.peak, Some(77));
    }
}
