//! Runs (jobs) on the `podman` kind (piece 4.3-H, C90, C128, C136).
//!
//! A run is one container of the role `run`, named after the run's
//! instance id like an instance's (`openseat-<instance id>`), labelled
//! with the Hub's label, its space, its instance id, its version and its
//! run id ([`RUN_LABEL`]). It runs as the space's container-side id, in
//! the image the version records, with the instance's shape: the same
//! limits, network rules, capabilities, `/tmp` and runtime directory
//! (C91's entries). The runs have a column of their own (C139(2)): file
//! and peer isolation are probed with run-shaped attempts, and the other
//! protections are those of the instances (C138(7)). `resource_limits` is
//! processor, memory and process count, present for runs as for instances
//! (C140(1)); the run's work copy and output are watched by the shim while
//! it runs (C140(2)), which is no bound.
//!
//! 1.  **The Hub's note** of the run (`<data dir>/podman-runs/<run>/`,
//!     never mounted in a container) is written before anything is made:
//!     the run's space, instance id and time limit. It is the kind's
//!     record of the start ([`Backend::run_was_started`]), and it names the
//!     run for the space's removal and its second look (C138(9)). It is
//!     removed last, by `remove_run`. Beside it the kind writes the mark
//!     `started`, synced, immediately before it asks Podman to start the
//!     run's container, after the gate; the note says that this build
//!     writes it. A note that says so, without the mark, is a run of
//!     which nothing ran, whatever was made; nothing else is read for
//!     that question (C153).
//! 2.  **The working copy** is made by the Hub in its own scratch
//!     (`runs::prepare_scratch`: the copy of the bundle and the values of
//!     the parameters), crossed into `data/runs/<run>/work`, given to the
//!     space's id, and removed from the Hub's scratch again. A run without
//!     a copy has its own read-only copy of the bundle, as an instance has.
//!     The output directory `data/runs/<run>/output` is the space's, empty.
//!     The copy costs the bundle's size twice for a moment, and one crossing
//!     (K-15 in `docs/podman.md`).
//! 3.  **The log** goes through a socket the Hub listens on, `l` in the
//!     run's Hub socket directory `<RUN_ROOT>/h/<id>` (mounted read-only):
//!     the Hub appends what comes to the run's log file, cut at the
//!     runner's `runs.log_limit` and [`RUN_LOG_MARGIN`] with a line saying
//!     so (C138(1), C139(3)); at the run's end what is still connected has
//!     [`LOG_DRAIN`] to come, and a tail cut then is said by a line too; no file of the
//!     Hub's is writable in the container. The shim copies the workload's
//!     output to the socket and connects again when the Hub went away, so
//!     that a run outlives the Hub (C136(2)); a new Hub listens again at
//!     its first look at the run.
//! 4.  **The time limit** is the shim's `--deadline` (`TERM`, then `KILL`
//!     after the shim's grace). A Hub that finds the run going long past
//!     it (the limit, the grace and [`LIMIT_MARGIN`]) ends it itself and
//!     notes that it did.
//! 5.  **The end** is decided from Podman's state of the run's own
//!     container (its exit status, its word on a kill for memory, its
//!     times), the kills for memory the Hub read in its scope, the Hub's
//!     notes of a stop or of its own end at the limit, and the shim's exit
//!     record only as a claim of the space where Podman's status agrees
//!     ([`run_end`]). It is written into the note before it is answered,
//!     and the same answer is given from then on.
//! 6.  **The output** of a run that succeeded and is to be kept is crossed
//!     out by maintenance (its archive's rules refuse what an output may
//!     not hold, and name the entry) into the Hub's output directory, and
//!     checked there by the Hub's rules (`runs::check_output`).
//! 7.  **Removal** (`remove_run`): the container, the runtime and socket
//!     directories, the run's trees and copy, the Hub's scratch, then the
//!     note. The log stays.

use super::{
    INSTANCE_LABEL, Live, PodmanBackend, SPACE_LABEL, STOP_TIMEOUT, VERSION_LABEL, container_name,
    env_key, image_env, lock, tmp_bytes, translate,
};
use crate::backend::{Backend, RunRef, io_error};
use crate::podman::api::{self, ApiError, ContainerInspect};
use crate::podman::maint::{self, MaintError, MaintOp, RUNTIME_ID, Tree};
use crate::podman::spec::{self, ContainerPlan, DATA_ROOT, HUB_LABEL, Mount, Net, RUN_ROOT, Role};
use crate::podman::transfer::TransferError;
use crate::podman::{drift, lifetime, netrules, rundir, trees};
use crate::runs;
use openseat_shim::RefusalKind;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, RunId, SpaceId};
use openseat_types::settings::Network;
use openseat_types::spec::{OutputTree, RunEnd, RunFinished, RunSpec, RunStatus};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The name of the file the shim reads for the moving deadline.
pub(crate) const DEADLINE_FILE: &str = "deadline";

/// The note, in a run's Hub socket directory, that the run's container is
/// made with a shim that reads [`DEADLINE_FILE`] (C153(1)). A release
/// before this one made the directory and no note, and its shims do not
/// read the file: a run it started, adopted after an upgrade, is never
/// given a deadline, and its row says it has none. It is written with the
/// directory, so no call to the engine is needed to know.
pub(crate) const DEADLINE_NOTE: &str = "deadline-read";

/// The file the shim reads for the moving deadline, on the clock that
/// counts from boot (C91): `deadline` in the run's Hub socket directory
/// `dir`,
/// which the container sees read-only and the workload cannot make or
/// remove entries in. The run's own directory is writable by the run, and
/// a workload that removed or replaced the file there would have no
/// moving deadline while its row says it has one (L3 of the review). The
/// new text is renamed into place, so a reader never sees a half-written
/// line. A directory that is gone is not made again: the run is over, and
/// what is made for it would stay (L5).
pub(crate) fn write_moving_deadline(
    dir: &Path,
    deadline: std::time::Duration,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    static WRITES: AtomicU64 = AtomicU64::new(0);
    // A name of its own for each write, so that two writers never share a
    // file. Only the Hub's user can make a file here; an exclusive create
    // never follows a link.
    let temporary = dir.join(format!(
        "{DEADLINE_FILE}.tmp.{}.{}",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&temporary)?;
    let written = (|| {
        // The mode is set after the create: the create's is cut by the
        // Hub's file mask, which the packaged unit sets to 077, and the
        // run's user must be able to read the file (C151(2)).
        file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        file.write_all(format!("boottime {}\n", deadline.as_secs()).as_bytes())?;
        drop(file);
        std::fs::rename(&temporary, dir.join(DEADLINE_FILE))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// The label of a run's container that holds its run id.
pub const RUN_LABEL: &str = "openseat.run";
/// The Hub's directory of its notes of runs on this kind, in its data
/// directory: never mounted in a container.
pub const RUNS_DIR: &str = "podman-runs";
/// The name of the log's socket in the run's Hub socket directory.
pub const RUN_LOG_SOCKET: &str = "l";
/// How much more of a run's log than the runner's `runs.log_limit` the
/// Hub keeps (C139(3)): the runner sees the log go over its limit and
/// stops the run before the cut.
pub const RUN_LOG_MARGIN: u64 = 1 << 20;
/// How long the end of a run's log may take to come once the Hub stops
/// serving it (C139(3)): what is still connected after it is cut, with a
/// line saying so.
pub const LOG_DRAIN: Duration = Duration::from_secs(5);

/// The most of a run's log the Hub keeps: the runner's `runs.log_limit`
/// and [`RUN_LOG_MARGIN`] (C139(3)).
pub fn run_log_cap(log_limit: u64) -> u64 {
    log_limit.saturating_add(RUN_LOG_MARGIN)
}

/// A run's log server ([`serve_log`]): its task, and how it is told to
/// stop and finish what is connected.
pub(super) struct LogServer {
    pub(super) task: tokio::task::JoinHandle<()>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}
/// How long past its time limit and the shim's grace a run may still be
/// going before the Hub ends it itself.
pub const LIMIT_MARGIN: Duration = Duration::from_secs(30);
/// How long a crossing of a run's working copy or output may take.
pub const CROSSING_LIMIT: Duration = Duration::from_secs(600);
/// How long `finish_run` waits for a run that still runs to end.
const FINISH_WAIT: Duration = Duration::from_secs(20);
/// The most connections to a run's log socket served at once.
const LOG_CONNECTIONS: usize = 4;
/// The directories and links an output may hold beside its files, for the
/// crossing's count of entries; the files themselves are counted by the
/// Hub's check (`limits.output_files`).
const OUTPUT_OTHER_ENTRIES: u64 = 4096;

/// The note's files.
const NOTE: &str = "run.json";
const STOP: &str = "stop";
const LIMIT: &str = "limit";
const END: &str = "end.json";
/// The run's scope as Podman reported it, noted at its start (C139(5)).
const SCOPE: &str = "scope";
/// Written by an earlier build when a start failed before any container
/// of the run was made, and still read in a note of such a build: a run
/// Podman does not know is then lost without a scope to look at (R5).
/// This build says the same by the absence of [`STARTED`].
const NOT_MADE: &str = "not-made";
/// The mark that Podman was asked to start the run's container: an empty
/// file, written and synced immediately before that call, after the
/// gate (C153(1)). A note that says the mark is written, without it, is
/// a run of which nothing ran.
const STARTED: &str = "started";
/// The kills for memory the Hub read in the run's scope (C139(6)).
const OOM: &str = "oom";
const FINISHED: &str = "finished.json";

/// The Hub's note of a run it started on this kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunNote {
    pub run: RunId,
    pub instance: InstanceId,
    pub space: SpaceId,
    /// The run's time limit, in milliseconds.
    pub timeout_ms: u64,
    /// The run has its own read-only copy of the bundle (no working copy).
    pub bundle_copy: bool,
    /// The kind that wrote this note writes the mark [`STARTED`] just
    /// before it asks Podman to start the run's container (C153(1)).
    /// `false` in a note of an earlier build, which says nothing so.
    #[serde(default)]
    pub marks_start: bool,
}

/// What the kind's own record says of whether anything of a run ran
/// (C153(2)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Started {
    /// No note: nothing of the run was started. The note of a start
    /// that got as far as its mark goes only when the Hub asks for the
    /// run's removal (C154(1)).
    NoNote,
    /// The note says the mark is written, and the mark is absent:
    /// Podman was never asked to start the run's container, whatever
    /// was made by then.
    Never,
    /// The mark is there, or the note is of a build that wrote none:
    /// the run counts as started.
    Maybe,
}

/// Reads [`Started`] from the run's note directory, and from nothing
/// else: not from Podman's state, which shows `created` again for a
/// container that ran once the runtime's own state was lost.
fn started_of(data_dir: &Path, run: RunId) -> std::io::Result<Started> {
    let Some(note) = read_json::<RunNote>(data_dir, run, NOTE)? else {
        return Ok(Started::NoNote);
    };
    if note.marks_start && read_file(data_dir, run, STARTED)?.is_none() {
        return Ok(Started::Never);
    }
    Ok(Started::Maybe)
}

/// Of a run whose container Podman does not know.
enum Gone {
    Lost,
    /// Not decided, and why.
    Undecided(String),
}

fn note_dir(data_dir: &Path, run: RunId) -> PathBuf {
    data_dir.join(RUNS_DIR).join(run.to_string())
}

/// Reads one file of a run's note: `None` when it is not there.
fn read_file(data_dir: &Path, run: RunId, name: &str) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(note_dir(data_dir, run).join(name)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(
    data_dir: &Path,
    run: RunId,
    name: &str,
) -> std::io::Result<Option<T>> {
    match read_file(data_dir, run, name)? {
        None => Ok(None),
        Some(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| std::io::Error::other(format!("the run's note `{name}`: {e}"))),
    }
}

/// The name a run's note directory has while it is removed: no run id,
/// so no reader takes it for a note.
fn going_name(run: RunId) -> String {
    format!(".going-{run}")
}

/// Removes a run's note directory in one step for every reader: it is
/// renamed away, and then removed. A removal cut off leaves no mark and
/// no end without their note under the run's id, which a later start of
/// the run would take over (C154(2)). What an earlier removal left under
/// the other name goes first.
fn remove_note_dir(data_dir: &Path, run: RunId) -> std::io::Result<()> {
    let top = data_dir.join(RUNS_DIR);
    let going = top.join(going_name(run));
    crate::runs::remove_tree(&going)?;
    match std::fs::rename(note_dir(data_dir, run), &going) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    std::fs::File::open(&top)?.sync_all()?;
    crate::runs::remove_tree(&going)
}

/// Writes one file of a run's note whole, making the note's directory.
fn write_file(data_dir: &Path, run: RunId, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let top = data_dir.join(RUNS_DIR);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&top)?;
    let dir = note_dir(data_dir, run);
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        // The new directory's entry is synced too (R16): a note whose
        // file is synced is never lost with its directory.
        Ok(()) => std::fs::File::open(&top)?.sync_all()?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    super::build::write_whole(&dir.join(name), bytes)
}

/// The kills for memory noted for the run: 0 when none are noted.
fn noted_kills(data_dir: &Path, run: RunId) -> std::io::Result<u64> {
    match read_file(data_dir, run, OOM)? {
        None => Ok(0),
        Some(bytes) => std::str::from_utf8(&bytes)
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .ok_or_else(|| std::io::Error::other("the run's note `oom` is not a count")),
    }
}

/// The runs that have a note, by id.
fn noted_runs(data_dir: &Path) -> std::io::Result<Vec<RunId>> {
    let top = data_dir.join(RUNS_DIR);
    if !top.exists() {
        return Ok(Vec::new());
    }
    Ok(crate::hub_dir::list(&top)?
        .into_iter()
        .filter_map(|name| name.parse().ok())
        .collect())
}

/// Each file of a run's note that cannot be read, named with its path
/// and what the operator may do (C139(5)): such a run is not decided, and
/// the space's removal waits for it, so `admin status` and `check` say it.
pub fn unreadable_notes(data_dir: &Path) -> Vec<String> {
    let said = |path: &Path, e: &dyn std::fmt::Display| {
        format!(
            "the note {} of a run cannot be read ({e}); nothing is decided from it. Look at \
             the file; once the run is over, remove its directory by hand",
            path.display()
        )
    };
    let runs = match noted_runs(data_dir) {
        Ok(runs) => runs,
        Err(e) => return vec![said(&data_dir.join(RUNS_DIR), &e)],
    };
    let mut out = Vec::new();
    for run in runs {
        let at = |name: &str| note_dir(data_dir, run).join(name);
        let checks: [(&str, std::io::Result<()>); 5] = [
            (NOTE, read_json::<RunNote>(data_dir, run, NOTE).map(drop)),
            (END, read_json::<RunStatus>(data_dir, run, END).map(drop)),
            (
                FINISHED,
                read_json::<RunFinished>(data_dir, run, FINISHED).map(drop),
            ),
            (OOM, noted_kills(data_dir, run).map(drop)),
            (SCOPE, read_file(data_dir, run, SCOPE).map(drop)),
        ];
        for (name, read) in checks {
            if let Err(e) = read {
                out.push(said(&at(name), &e));
            }
        }
    }
    out
}

/// Nanoseconds since the epoch of a time as Podman writes it (RFC 3339,
/// with a fraction of a second and `Z` or an offset). `None` for anything
/// else, and for Podman's "never" (the year 1).
pub fn epoch_nanos(text: &str) -> Option<i128> {
    let b = text.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let part = text.get(from..from + len)?;
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let (year, month, day) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (hour, minute, second) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 {
        return None;
    }
    let mut at = 19;
    let mut nanos: i128 = 0;
    if b.get(at) == Some(&b'.') {
        at += 1;
        let start = at;
        while b.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        let digits = &text[start..at];
        if digits.is_empty() {
            return None;
        }
        let mut padded: String = digits.chars().take(9).collect();
        while padded.len() < 9 {
            padded.push('0');
        }
        nanos = padded.parse().ok()?;
    }
    let offset_secs: i64 = match b.get(at) {
        Some(b'Z' | b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            if b.get(at + 3) != Some(&b':') {
                return None;
            }
            let secs = num(at + 1, 2)? * 3600 + num(at + 4, 2)? * 60;
            if *sign == b'+' { secs } else { -secs }
        }
        _ => return None,
    };
    // Days from the civil date (H. Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs;
    Some(i128::from(secs) * 1_000_000_000 + nanos)
}

fn now_nanos() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// How long the container ran by Podman's times, when both are known.
fn ran_for(found: &ContainerInspect) -> Option<Duration> {
    let started = epoch_nanos(found.state.started_at.as_deref()?)?;
    let finished = epoch_nanos(found.state.finished_at.as_deref()?)?;
    u64::try_from(finished - started)
        .ok()
        .map(Duration::from_nanos)
}

/// The shim's deadline for a time limit: whole seconds, rounded up, at
/// least one (as [`PodmanBackend::run_plan`] gives it).
pub fn shim_deadline(limit: Duration) -> Duration {
    Duration::from_secs((limit.as_secs() + u64::from(limit.subsec_nanos() > 0)).max(1))
}

/// What the kind knows of a run's end beside Podman's state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EndNotes {
    /// The Hub asked for the stop (`stop_run`).
    pub stopped: bool,
    /// The Hub ended the run itself, long past its time limit.
    pub limit: bool,
    /// The kills for memory the Hub read in the container's scope while
    /// it ran.
    pub seen_kills: u64,
    /// The run's time limit, when the note has it.
    pub timeout: Option<Duration>,
    /// The moving deadline the Hub wrote for the run had come when Podman
    /// says its container ended ([`moving_deadline_came`]).
    pub deadline_came: bool,
}

/// Whether the moving deadline `at` (seconds on the clock that counts
/// from boot, as the Hub wrote it into the run's deadline file) had come
/// when the container finished, by the Hub's own clocks: Podman's
/// `FinishedAt` is a time of day, so it is carried to the clock from boot
/// by how long ago it is now. The shim ends the run at the first second
/// that is not before the deadline, so the end is never before it; a
/// time of day that was set in between may move the end by what it was
/// set by, and [`LIMIT_TOLERANCE`] is allowed for the two readings.
/// `None` for the end (Podman's time cannot be read) is no deadline.
pub fn moving_deadline_came(
    at: u64,
    finished: Option<i128>,
    wall_now: i128,
    boot_now: Duration,
) -> bool {
    let Some(finished) = finished else {
        return false;
    };
    let ago = (wall_now - finished).max(0);
    let finished_boot = boot_now.as_nanos() as i128 - ago;
    finished_boot + LIMIT_TOLERANCE.as_nanos() as i128 >= i128::from(at) * 1_000_000_000
}

/// The moving deadline in the run's Hub socket directory `dir`, when the
/// Hub wrote one there: only the Hub's user makes or changes that file.
fn written_deadline(dir: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(dir.join(DEADLINE_FILE)).ok()?;
    match openseat_shim::exec::parse_deadline_file(&text)? {
        (openseat_shim::exec::DeadlineClock::Boottime, at) => Some(at),
        (openseat_shim::exec::DeadlineClock::Monotonic, _) => None,
    }
}

/// How much shorter than its limit Podman's own measure of a run may be
/// when the shim's deadline ended it. Podman takes `StartedAt` when its
/// start of the container returned, after the container's first process
/// began, so its measure falls short of the shim's by the start's own
/// latency; the shim's deadline is the limit rounded up to whole seconds
/// from the shim's own start.
pub const LIMIT_TOLERANCE: Duration = Duration::from_secs(1);

/// How a run's container that is no longer running ended (C136, C137(9),
/// C139(6)), from Podman's state (`found`), the Hub's notes, and the exit
/// record only as a claim of the space, in this order:
///
/// 1.  killed for memory: Podman says so, or the Hub read a kill in the
///     run's scope (noted on disk when read); a claim of the record alone
///     never makes one, and 137 without either is a failure with 137;
/// 2.  ended at its time limit: the Hub ended it itself past its limit, or
///     Podman's own times show that it ran its limit, or ran within
///     [`LIMIT_TOLERANCE`] of it and ended by `TERM` or `KILL` (143, 137)
///     or with the shim's claim of the deadline. Where Podman's times
///     cannot be read, the limit is never believed and the status decides;
///     (a run the shim ended at its moving deadline is [`RunEnd::Deadline`],
///     after this and before 3.: it ended by `TERM` or `KILL`, and either
///     the deadline the Hub wrote for it had come by then, on the Hub's
///     own clock, or the record claims so; on a real host the Hub cannot
///     read the record, and its own file decides);
/// 3.  stopped by the Hub: the Hub asked, and the status is 143 or 137 or
///     the record names a signal that the status carries;
/// 4.  ended for a tree past its limits: the shim's status 251, unless
///     its record is read and says that the limit did not end it; then
///     it is a failure with 251 (8.). A record without the field (an
///     older shim's) or none read leaves the status's reading (C157(3));
/// 5.  success: status 0, on every kind;
/// 6.  stopped by a clean signal (`TERM`, `INT`, `HUP`, `PIPE`) that the
///     status carries and the record names, whoever sent it;
/// 7.  failed before the command started: 126 and the record says what
///     failed;
/// 8.  failed, with Podman's status.
///
/// The limit's end, a kill for memory and a stop carry no exit status, as
/// the helper answers them for the `systemd` kind.
pub fn run_end(
    found: &ContainerInspect,
    claims: Option<openseat_shim::exit::ExitRecord>,
    notes: EndNotes,
) -> RunStatus {
    let code = found.state.exit_code;
    let ended = maint::describe_end(code, found.state.oom_killed, claims, true);
    let claim = ended.claims;
    let signalled = claim
        .and_then(|c| c.signal)
        .filter(|s| code == Some(128 + s));
    let without = |end| RunStatus::Ended {
        end,
        exit_code: None,
    };
    if ended.oom_killed == Some(true) || notes.seen_kills > 0 {
        return without(RunEnd::OomKilled);
    }
    // Compared with the shim's deadline, the limit rounded up to whole
    // seconds (R10): a run of a 2.5 s limit that ends by itself at 2.7 s
    // did not run its limit. In the last second before it, an end by
    // `TERM` or `KILL` is read as the limit's: the shim's claim is mostly
    // unreadable, and a workload that ends so by itself then is not told
    // apart; that reading blames the limit, not the content.
    let at_limit = match (notes.timeout.map(shim_deadline), ran_for(found)) {
        (Some(deadline), Some(ran)) => {
            ran >= deadline
                || (ran.saturating_add(LIMIT_TOLERANCE) >= deadline
                    && (matches!(code, Some(143 | 137)) || ended.deadline))
        }
        _ => false,
    };
    if notes.limit || at_limit {
        return without(RunEnd::TimedOut);
    }
    // The moving deadline (C112): the shim ended it at the deadline file's
    // time. The file is the Hub's own, and the run cannot change it: an
    // end by the kill's status at or after its time is the deadline's.
    // The record is mostly unreadable (as above), so it cannot be what
    // decides; where it is read, its claim counts as before, with the
    // status the kill gives.
    if (notes.deadline_came || (claim.is_some_and(|c| c.moved_deadline) && ended.deadline))
        && (matches!(code, Some(143 | 137)) || signalled.is_some())
    {
        return without(RunEnd::Deadline);
    }
    if notes.stopped && (matches!(code, Some(143 | 137)) || signalled.is_some()) {
        return without(RunEnd::Stopped);
    }
    // The shim ended it for a tree past its limits (C140(2)): its status.
    // A workload can give itself that status too (C157(3)): where the
    // shim's record is read and says that the limit did not end it, the
    // run failed with its own status. A record that says nothing of it
    // (an older shim's), or none read (on a real host the Hub usually
    // cannot read it), leaves the status's reading. A record a workload
    // changed only blames the workload itself.
    if code == Some(i32::from(openseat_shim::watch::TREE_LIMIT_STATUS))
        && claim.and_then(|c| c.tree_limit) != Some(false)
    {
        return without(RunEnd::TreeLimit);
    }
    if code == Some(0) {
        return RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: code,
        };
    }
    // TERM, INT, HUP, PIPE: an end the service manager also calls clean.
    if signalled.is_some_and(|s| matches!(s, 15 | 2 | 1 | 13)) {
        return without(RunEnd::Stopped);
    }
    if code == Some(126)
        && let Some(failed) = claim.and_then(|c| c.failed)
    {
        let what = match failed {
            openseat_shim::exit::Failure::Log => "its log could not be opened",
            openseat_shim::exit::Failure::Env => "its environment file could not be read",
            openseat_shim::exit::Failure::Relay => "its relay could not listen",
            openseat_shim::exit::Failure::Start => "its command could not be started",
        };
        return RunStatus::SetupFailed {
            message: format!("the run did not start: {what} (the run's log says more)"),
        };
    }
    RunStatus::Ended {
        end: RunEnd::Failed,
        exit_code: code,
    }
}

/// Whether Podman's status of a container is one that no longer runs
/// (or never ran).
fn not_running(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("exited" | "stopped" | "created" | "configured" | "initialized")
    )
}

/// The run's log server: what comes through its socket is appended to the
/// run's log file, up to `cap` bytes in the file, then a line saying the
/// rest is cut; past it the rest is read and dropped, so that the writer
/// is never held up. Told to stop, it takes no more connections and
/// keeps what the connected ones still send for up to [`LOG_DRAIN`]; a
/// tail it then drops is said by a line (C139(3)). Dropping the task
/// closes every connection.
fn serve_log(
    listener: std::os::unix::net::UnixListener,
    mut file: std::fs::File,
    cap: u64,
) -> std::io::Result<LogServer> {
    use std::io::Write;
    use tokio::io::AsyncReadExt;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::UnixListener::from_std(listener)?;
    let kept = file.metadata().map(|m| m.len()).unwrap_or(0);
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let (mut written, mut cut) = (kept, kept >= cap);
        let mut keep = |file: &mut std::fs::File, bytes: &[u8]| {
            if cut {
                return;
            }
            let room = usize::try_from(cap.saturating_sub(written)).unwrap_or(usize::MAX);
            let kept = &bytes[..bytes.len().min(room)];
            let _ = file.write_all(kept);
            written += kept.len() as u64;
            if kept.len() < bytes.len() {
                cut = true;
                let _ = write!(
                    file,
                    "\nopenseat: the run's log is cut here, at {cap} bytes (the runs' log \
                     limit and a margin); the rest of it is not kept\n"
                );
            }
        };
        let mut connections = tokio::task::JoinSet::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    if connections.len() >= LOG_CONNECTIONS {
                        continue;
                    }
                    let tx = tx.clone();
                    connections.spawn(async move {
                        let mut buf = vec![0u8; 64 * 1024];
                        loop {
                            match stream.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if tx.send(buf[..n].to_vec()).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
                Some(bytes) = rx.recv() => keep(&mut file, &bytes),
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
        // Stopped: no new connection; what is connected has its moment.
        drop(listener);
        drop(tx);
        let deadline = tokio::time::Instant::now() + LOG_DRAIN;
        let drained = loop {
            tokio::select! {
                got = rx.recv() => match got {
                    Some(bytes) => keep(&mut file, &bytes),
                    // Every connection ended and everything sent is kept.
                    None => break true,
                },
                () = tokio::time::sleep_until(deadline) => break false,
            }
        };
        if !drained {
            connections.abort_all();
            while let Ok(bytes) = rx.try_recv() {
                keep(&mut file, &bytes);
            }
            let _ = write!(
                file,
                "\nopenseat: the end of the run's log may be missing: a writer was still \
                 connected {} s after the Hub stopped reading the log\n",
                LOG_DRAIN.as_secs()
            );
        }
        let _ = file.flush();
    });
    Ok(LogServer {
        task,
        stop: Some(stop_tx),
    })
}

/// The line that says a run's log was not read for a while (R7): the
/// shim counts what it could not deliver, but not what a Hub that stopped
/// had read and not yet written, nor what a run wrote at its end while no
/// Hub listened.
fn unread_line(when: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    format!(
        "\nopenseat: the Hub was not reading this log between an earlier Hub's stop and {when} \
         {}; lines of the run may be missing here\n",
        openseat_types::api::Timestamp::from_millis(now)
    )
}

impl PodmanBackend {
    fn data_dir(&self) -> PathBuf {
        self.settings.layout.data_dir().to_path_buf()
    }

    async fn note_of(&self, run: RunId) -> Result<Option<RunNote>> {
        let data = self.data_dir();
        maint::blocking(move || read_json::<RunNote>(&data, run, NOTE))
            .await
            .map_err(|e| self.maint_error("the run's note", e))?
            .map_err(|e| self.note_unreadable(run, NOTE, &e))
    }

    async fn note_file(&self, run: RunId, name: &'static str, bytes: Vec<u8>) -> Result<()> {
        let data = self.data_dir();
        maint::blocking(move || write_file(&data, run, name, &bytes))
            .await
            .map_err(|e| self.maint_error("the run's note", e))?
            .map_err(|e| io_error("cannot write the run's note", &e))
    }

    async fn has_note_file(&self, run: RunId, name: &'static str) -> bool {
        let data = self.data_dir();
        maint::blocking(move || read_file(&data, run, name).ok().flatten().is_some())
            .await
            .unwrap_or(false)
    }

    /// Notes the run's scope and the kills for memory the Hub read in it,
    /// on disk, so that a later Hub decides from them too (C139(5), (6)).
    /// A failure to write is said and answered: the start fails for it
    /// (R5); a look tries again at the next one.
    async fn note_scope(
        &self,
        live: &Live,
        run: RunId,
        name: &str,
        found: Option<&ContainerInspect>,
    ) -> std::result::Result<(), String> {
        if let Some(found) = found {
            self.note_cgroup(live, name, found);
        }
        let (path, kills) = {
            let lifetimes = lock(&self.lifetimes);
            (
                lifetimes.cgroups.get(name).map(|(p, _)| p.clone()),
                lifetimes.oom.get(name).copied().unwrap_or(0),
            )
        };
        let data = self.data_dir();
        let written = maint::blocking(move || -> std::io::Result<()> {
            if let Some(path) = path
                && read_file(&data, run, SCOPE)?.as_deref() != Some(path.as_bytes())
            {
                write_file(&data, run, SCOPE, path.as_bytes())?;
            }
            if kills > noted_kills(&data, run)? {
                write_file(&data, run, OOM, kills.to_string().as_bytes())?;
            }
            Ok(())
        })
        .await;
        let failed = match written {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(e) => Some(e.to_string()),
        };
        if let Some(e) = &failed {
            tracing::warn!(
                backend = %self.name(),
                run = %run,
                "the run's scope or its kills for memory could not be noted: {e}"
            );
        }
        failed.map_or(Ok(()), Err)
    }

    /// The runs whose note names `space`.
    pub(super) async fn runs_of_space(&self, space: SpaceId) -> Result<Vec<RunId>> {
        let data = self.data_dir();
        let found = maint::blocking(move || -> std::io::Result<Vec<RunId>> {
            let mut out = Vec::new();
            for run in noted_runs(&data)? {
                // A note that cannot be read may be the space's.
                match read_json::<RunNote>(&data, run, NOTE) {
                    Ok(Some(note)) if note.space != space => {}
                    _ => out.push(run),
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| self.maint_error("the notes of runs", e))?
        .map_err(|e| {
            io_error(
                &format!(
                    "cannot list the notes of runs in {}; the space's removal waits until it can",
                    self.data_dir().join(RUNS_DIR).display()
                ),
                &e,
            )
        })?;
        Ok(found)
    }

    /// The host id of the space's id, from the records.
    async fn space_host(&self, live: &Live, space: SpaceId) -> Result<u32> {
        let uid = self.records.container_uid(space).await?.ok_or_else(|| {
            Error::new(
                ErrorCode::RunLost,
                "the run's space has no container-side id on this backend",
            )
        })?;
        crate::podman::ids::host_id(&live.info.host.id_mappings.uidmap, uid).ok_or_else(|| {
            Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!("the runtime's id mapping does not hold the space's id {uid}"),
            )
        })
    }

    /// Binds the run's log socket in its Hub socket directory, gives it to
    /// the space's host id, and serves it ([`serve_log`]). A socket left by
    /// an earlier Hub at that name is replaced.
    async fn listen_for_log(&self, run: RunId, instance: &InstanceId, host: u32) -> Result<()> {
        if lock(&self.run_logs).contains_key(&run) {
            return Ok(());
        }
        let dir = self.host.trees.run_h.join(instance.as_str());
        let log = runs::run_log(&self.settings.layout, run);
        let bound = maint::blocking(
            move || -> std::io::Result<(std::os::unix::net::UnixListener, std::fs::File)> {
                let at = dir.join(RUN_LOG_SOCKET);
                if let Ok(meta) = std::fs::symlink_metadata(&at) {
                    use std::os::unix::fs::FileTypeExt;
                    if !meta.file_type().is_socket() {
                        return Err(std::io::Error::other(
                            "something other than a socket is at the run's log socket's name",
                        ));
                    }
                    std::fs::remove_file(&at)?;
                }
                let listener = std::os::unix::net::UnixListener::bind(&at)?;
                rundir::open_socket_to(&dir, RUN_LOG_SOCKET, host)?;
                if let Some(parent) = log.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)?;
                // A log that holds something, and no server of this
                // object's: an earlier Hub read it, and what the run wrote
                // since that Hub stopped, before this one listens, may be
                // missing (R7).
                if file.metadata()?.len() > 0 {
                    use std::io::Write;
                    write!(file, "{}", unread_line("until"))?;
                }
                Ok((listener, file))
            },
        )
        .await
        .map_err(|e| self.maint_error("the run's log socket", e))?
        .map_err(|e| self.owner_io_error("cannot listen for the run's log", &e))?;
        let server = serve_log(bound.0, bound.1, run_log_cap(self.settings.run_log_limit))
            .map_err(|e| self.owner_io_error("cannot listen for the run's log", &e))?;
        if let Some(old) = lock(&self.run_logs).insert(run, server) {
            old.task.abort();
        }
        Ok(())
    }

    /// Stops serving the run's log: no new connection, and what is
    /// connected has [`LOG_DRAIN`] to come; a tail cut then is said by a
    /// line in the log (C139(3)). Answers whether this object served it.
    async fn stop_log(&self, run: RunId) -> bool {
        let server = lock(&self.run_logs).remove(&run);
        let served = server.is_some();
        if let Some(mut server) = server {
            if let Some(stop) = server.stop.take() {
                let _ = stop.send(());
            }
            let wait = LOG_DRAIN + Duration::from_secs(1);
            if tokio::time::timeout(wait, &mut server.task).await.is_err() {
                server.task.abort();
            }
        }
        served
    }

    /// The pairs of [`translate`] for a run.
    fn run_pairs(&self, spec: &RunSpec) -> Vec<(String, String)> {
        let id = &spec.instance_id;
        let trees = &self.host.trees;
        let layout = &self.settings.layout;
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let run = spec.run_id.to_string();
        let mut pairs = vec![
            (text(&layout.run_run_dir(id)), format!("{RUN_ROOT}/i/{id}")),
            (
                text(&layout.instance_run_dir(id)),
                format!("{RUN_ROOT}/i/{id}"),
            ),
            (
                text(&layout.hub_socket_dir(id)),
                format!("{RUN_ROOT}/h/{id}"),
            ),
            (
                text(&trees.run_i.join(id.as_str())),
                format!("{RUN_ROOT}/i/{id}"),
            ),
            (
                text(&trees.run_h.join(id.as_str())),
                format!("{RUN_ROOT}/h/{id}"),
            ),
            (
                text(&spec.space_data_path),
                text(&Tree::Space(spec.space_id).path()),
            ),
            (
                text(&spec.bundle_path),
                format!("{DATA_ROOT}/data/bundles/{}/{id}", spec.space_id),
            ),
        ];
        if let Some(work) = &spec.work_path {
            pairs.push((text(work), text(&Tree::RunTree(run.clone(), false).path())));
        }
        if let Some(output) = &spec.output_path {
            pairs.push((text(output), text(&Tree::RunTree(run, true).path())));
        }
        if let Some(env) = &spec.env_path
            && let Some(key) = env_key(env)
        {
            pairs.push((text(env), format!("{DATA_ROOT}/data/envs/{key}")));
        }
        pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        pairs
    }

    /// The trees of a run its shim watches, with their limits (C140(2)).
    pub(super) fn run_watches(&self, spec: &RunSpec) -> Vec<openseat_shim::watch::Watched> {
        let output = self.settings.output_limits;
        let bundle = self.settings.bundle_limits;
        let run_id = spec.run_id.to_string();
        let mut watched = Vec::new();
        if spec.work_path.is_some() {
            watched.push(openseat_shim::watch::Watched {
                max_bytes: bundle.max_bytes.saturating_add(output.size).max(1),
                max_entries: bundle.max_entries.saturating_add(output.files).max(1),
                path: Tree::RunTree(run_id.clone(), false).path(),
            });
        }
        if spec.output_path.is_some() {
            watched.push(openseat_shim::watch::Watched {
                max_bytes: output.size.max(1),
                max_entries: output.files.max(1),
                path: Tree::RunTree(run_id, true).path(),
            });
        }
        watched
    }

    /// The container's plan for a run: an instance's shape (C138(7)),
    /// with the run's trees instead of the instance's log, its log through
    /// the socket in its Hub socket directory, and its time limit as the
    /// shim's deadline.
    pub(super) fn run_plan(
        &self,
        spec: &RunSpec,
        hub_label: &str,
        image: &str,
        image_env: spec::ImageEnv,
        uid: u32,
    ) -> ContainerPlan {
        let id = &spec.instance_id;
        let pairs = self.run_pairs(spec);
        let run_id = spec.run_id.to_string();
        let run = format!("{RUN_ROOT}/i/{id}");
        let sockets = format!("{RUN_ROOT}/h/{id}");
        let same = |path: String, writable: bool| Mount {
            source: path.clone().into(),
            target: path.into(),
            writable,
        };
        let text = |p: PathBuf| p.to_string_lossy().into_owned();
        let mut mounts = vec![
            same(run.clone(), true),
            same(text(Tree::Space(spec.space_id).path()), true),
            same(sockets.clone(), false),
        ];
        if spec.work_path.is_some() {
            mounts.push(same(
                text(Tree::RunTree(run_id.clone(), false).path()),
                true,
            ));
        } else {
            mounts.push(same(
                format!("{DATA_ROOT}/data/bundles/{}/{id}", spec.space_id),
                false,
            ));
        }
        if spec.output_path.is_some() {
            mounts.push(same(text(Tree::RunTree(run_id.clone(), true).path()), true));
        }
        if let Some(key) = spec.env_path.as_deref().and_then(env_key) {
            mounts.push(same(format!("{DATA_ROOT}/data/envs/{key}"), false));
        }
        let labels = BTreeMap::from([
            (HUB_LABEL.to_owned(), hub_label.to_owned()),
            (SPACE_LABEL.to_owned(), spec.space_id.to_string()),
            (INSTANCE_LABEL.to_owned(), id.to_string()),
            (VERSION_LABEL.to_owned(), spec.version_id.to_string()),
            (RUN_LABEL.to_owned(), run_id),
        ]);
        // Whole seconds, at least one: the shim's deadline.
        let deadline = shim_deadline(spec.timeout.as_std()).as_secs();
        let mut shim_args: Vec<String> = [
            "exec".to_owned(),
            "--env".to_owned(),
            format!("{run}/{}", rundir::ENV_FILE),
            "--log".to_owned(),
            format!("{sockets}/{RUN_LOG_SOCKET}"),
            "--exit".to_owned(),
            format!("{run}/{}", rundir::EXIT_FILE),
            "--deadline".to_owned(),
            deadline.to_string(),
            "--deadline-file".to_owned(),
            format!("{sockets}/{DEADLINE_FILE}"),
        ]
        .into();
        // The run's trees, watched while it runs (C140(2)): the output by
        // its own limits, the work copy by the bundle's and the output's.
        for watched in self.run_watches(spec) {
            shim_args.push("--watch".to_owned());
            shim_args.push(watched.to_arg());
        }
        shim_args.push("--".to_owned());
        shim_args.extend(spec.command.iter().map(|w| translate(&pairs, w)));
        let limits = spec::Limits::from_spec(&spec.limits);
        ContainerPlan {
            role: Role::Run,
            name: container_name(id),
            image_id: image.to_owned(),
            user: (uid, uid),
            work_dir: PathBuf::from(translate(&pairs, &spec.workdir.to_string_lossy())),
            image_env,
            mounts,
            volumes: Default::default(),
            tmp_bytes: tmp_bytes(limits.memory_bytes),
            limits,
            network: match spec.network {
                Network::Allow => Net::Pasta,
                Network::Deny => Net::None,
            },
            labels,
            shim_args,
            stop_timeout: STOP_TIMEOUT,
            capabilities: Vec::new(),
        }
    }

    pub(super) async fn start_run_kind(&self, spec: RunSpec) -> Result<RunRef> {
        let live = self.live()?;
        let _working = self.work_on(spec.space_id, "a run of the space").await?;
        let run = RunRef {
            run_id: spec.run_id,
            instance_id: spec.instance_id.clone(),
        };
        if spec.command.is_empty() {
            return Err(Error::new(ErrorCode::RunFailed, "the run command is empty"));
        }
        let Some(image) = spec.image.clone() else {
            return Err(crate::error::unsupported_here(
                "a run on a `podman` backend runs in an image, and its version names none",
            ));
        };
        let name = container_name(&spec.instance_id);
        {
            let mut lifetimes = lock(&self.lifetimes);
            if lifetimes.removing.contains_key(&spec.space_id) {
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    "the space is being removed: nothing of it starts",
                ));
            }
            if lifetimes.starting.contains_key(&name)
                || lifetimes.owners.contains_key(&spec.instance_id)
            {
                return Err(super::id_in_use(&spec.instance_id));
            }
            lifetimes.starting.insert(name.clone(), spec.space_id);
        }
        let started = self.start_run_inner(&live, &spec, &image).await;
        lock(&self.lifetimes).starting.remove(&name);
        if let (Err(e), Some(path)) = (&started, &spec.env_path)
            && self.run_was_started_kind(&run).await == Some(false)
            && self.lost_environment(path, e).await
        {
            return Err(crate::error::environment_missing());
        }
        started.map(|()| run)
    }

    async fn start_run_inner(&self, live: &Live, spec: &RunSpec, image: &str) -> Result<()> {
        // What an earlier try of the run left is removed first (C150(1)),
        // whatever the start is then answered.
        if let Some(left) = self.note_of(spec.run_id).await? {
            self.remove_earlier_try(live, spec, &left).await?;
        }
        // A refusal that stands is one made before anything was started
        // (C148(1)): the run waits for the backend, and is not lost.
        // One start is the test of the refusal (C149(1)).
        let mut test = self.refusal_gate()?;
        self.may_start(live, spec.space_id).await?;
        let name = container_name(&spec.instance_id);
        match live.client.inspect(&name).await {
            Err(ApiError::Status { code: 404, .. }) => {}
            Ok(_) => return Err(super::id_in_use(&spec.instance_id)),
            Err(e) => return Err(self.api_error("the run's id cannot be looked up", &e)),
        }
        let run_dir = self.host.trees.run_i.join(spec.instance_id.as_str());
        if std::fs::symlink_metadata(&run_dir).is_ok() {
            return Err(super::id_in_use(&spec.instance_id));
        }
        let (volumes, _held) = self.start_volumes(live, &spec.volumes).await?;
        if spec.network == Network::Allow {
            if let Some(why) = lock(&self.state).allow_refused.clone() {
                return Err(Error::new(ErrorCode::BackendRuntimeRefused, why));
            }
            let addresses = (self.host.addresses)().map_err(|why| {
                Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!("the host's addresses cannot be read: {why}"),
                )
            })?;
            netrules::check_before_allowed_start(&self.host.show, live.runtime.0, &addresses)
                .await
                .map_err(|why| {
                    Error::new(
                        ErrorCode::BackendRuntimeRefused,
                        format!("a run with an allowed network is not started: {why}"),
                    )
                })?;
        }
        // Whether a keep tag was removed after the look (C148(3)).
        let seen = self.keep_seen();
        let found_image = live
            .client
            .image_inspect(image)
            .await
            .map_err(|e| match e {
                ApiError::Status { code: 404, .. } => self.image_gone(image),
                e => self.api_error("cannot inspect the run's image", &e),
            })?;
        self.image_here(&found_image.id);
        api::check_image(&found_image).map_err(|e| self.api_error("the run's image", &e))?;
        // Kept from now on, whatever the hourly pass last saw (C141(1)).
        // Held until what is started exists (C148(3)).
        let _kept = self.keep_now(live, &found_image, seen).await?;
        let (uid, host) = self.space_ids(live, spec.space_id).await?;
        // The kind's record of the start, before anything is made.
        let note = RunNote {
            run: spec.run_id,
            instance: spec.instance_id.clone(),
            space: spec.space_id,
            timeout_ms: u64::try_from(spec.timeout.as_std().as_millis()).unwrap_or(u64::MAX),
            bundle_copy: spec.work_path.is_none(),
            marks_start: true,
        };
        let bytes = serde_json::to_vec(&note).expect("a note is JSON");
        self.note_file(spec.run_id, NOTE, bytes).await?;
        let made = self
            .make_run(live, spec, (uid, host), &found_image, volumes, &mut test)
            .await;
        match made {
            Ok(()) => {
                lock(&self.lifetimes)
                    .owners
                    .insert(spec.instance_id.clone(), host);
                // Its scope, as the start read it, for a later Hub, before
                // the start is answered: a run whose scope could not be
                // noted is not started (R5).
                if let Err(why) = self.note_scope(live, spec.run_id, &name, None).await {
                    // The mark is written: the record stays (C154(1)).
                    if let Err(left) = self.remove_run_parts(live, &note, None, true).await {
                        tracing::warn!(
                            backend = %self.name(),
                            run = %spec.run_id,
                            "what a run whose scope was not noted made is not all removed: {}",
                            left.message
                        );
                    }
                    return Err(Error::new(
                        ErrorCode::BackendRuntimeUnavailable,
                        format!(
                            "the run's scope could not be noted ({why}), so a later Hub could \
                             not tell how it ended: it was stopped and removed"
                        ),
                    ));
                }
                Ok(())
            }
            Err((e, Some(container))) if crate::error::started_and_refused(&e) => {
                // The run has run: it is stopped, and what it made is
                // kept for the Hub, which stores its end and only then
                // removes it (C146(4), C136(1)). One that cannot be
                // stopped is answered as a start whose outcome is not
                // known, without the mark.
                lock(&self.lifetimes)
                    .owners
                    .insert(spec.instance_id.clone(), host);
                let run = RunRef {
                    run_id: spec.run_id,
                    instance_id: spec.instance_id.clone(),
                };
                match self.stop_run_kind(&run, Duration::ZERO).await {
                    Ok(()) => {
                        let mut stopped = e;
                        stopped.message =
                            format!("{}; the run had started, and was stopped", stopped.message);
                        Err(stopped)
                    }
                    Err(stop) => {
                        tracing::warn!(
                            backend = %self.name(),
                            run = %spec.run_id,
                            container = %container,
                            "a run whose runtime was refused after its start could not be \
                             stopped: {}",
                            stop.message
                        );
                        let mut unknown = crate::error::unmarked(e);
                        unknown.message = format!(
                            "{}; the run had started and could not be stopped yet: {}",
                            unknown.message, stop.message
                        );
                        Err(unknown)
                    }
                }
            }
            Err((e, container)) => {
                // A start that failed after the mark was written, or
                // whose mark cannot be read, may have run: the kind
                // keeps its record of it, with the run's end as lost,
                // and the Hub removes it after it stored the end
                // (C154(1)). Before the mark nothing ran, and nothing
                // is kept.
                // No note at all is no record to keep: an end stored
                // then would be one without its note (C156).
                let keep = !matches!(
                    self.started(spec.run_id).await,
                    Ok(Started::Never | Started::NoNote)
                );
                if let Err(left) = self
                    .remove_run_parts(live, &note, container.as_deref(), keep)
                    .await
                {
                    tracing::warn!(
                        backend = %self.name(),
                        run = %spec.run_id,
                        "what a run that did not start made is not all removed: {}",
                        left.message
                    );
                }
                Err(e)
            }
        }
    }

    /// Removes what an earlier try of the run left (C150(1)): the run's
    /// note names another start than this one, as after a test start
    /// that no source of liveness saw and whose removal failed, or was
    /// cut off by a Hub that stopped. Its container is stopped by then,
    /// and goes with its directories and the note; the start then goes
    /// on as the run's first.
    ///
    /// A container of the earlier start that still runs, or that is not
    /// the run's, is never touched: the id is in use, as before. A
    /// removal that fails is answered as busy with what an earlier try
    /// left ([`crate::error::busy_with_earlier_try`]), before this start
    /// made anything: the Hub asks again, and when it has asked for its
    /// whole busy time, the run waits again and is not lost (C151(5)).
    async fn remove_earlier_try(&self, live: &Live, spec: &RunSpec, left: &RunNote) -> Result<()> {
        if left.instance == spec.instance_id {
            return Err(super::id_in_use(&spec.instance_id));
        }
        match live.client.inspect(&container_name(&left.instance)).await {
            Err(ApiError::Status { code: 404, .. }) => {}
            Ok(found) => {
                let ours = found.config.labels.get(RUN_LABEL) == Some(&spec.run_id.to_string());
                if !ours || !not_running(found.state.status.as_deref()) {
                    return Err(super::id_in_use(&spec.instance_id));
                }
            }
            Err(e) => {
                return Err(crate::error::busy(
                    crate::error::EARLIER_TRY,
                    format!(
                        "what an earlier start of the run left cannot be looked up yet: {}",
                        self.api_error("the container", &e).message
                    ),
                ));
            }
        }
        let earlier = RunRef {
            run_id: spec.run_id,
            instance_id: left.instance.clone(),
        };
        match self.remove_run_kind(&earlier).await {
            Ok(()) => {
                tracing::info!(
                    backend = %self.name(),
                    run = %spec.run_id,
                    "what an earlier start of the run left was removed before this start"
                );
                Ok(())
            }
            Err(e) => Err(crate::error::busy(
                crate::error::EARLIER_TRY,
                format!(
                    "what an earlier start of the run left cannot be removed yet: {}",
                    e.message
                ),
            )),
        }
    }

    /// Makes what the run needs and starts its container. On a failure,
    /// the error and the container's id if one was made: the caller
    /// removes everything. `test` is the guard of a start that is the
    /// test of a refusal; one taken at the gate before the container's
    /// start is left in it, for as long as the caller's start lasts.
    async fn make_run<'a>(
        &'a self,
        live: &Live,
        spec: &RunSpec,
        (uid, host): (u32, u32),
        found_image: &api::ImageInspect,
        volumes: spec::Volumes,
        test: &mut Option<super::TestGuard<'a>>,
    ) -> std::result::Result<(), (Error, Option<String>)> {
        let fail = |e: Error| (e, None);
        let run = spec.run_id.to_string();
        let layout = self.settings.layout.clone();
        runs::prepare_scratch_blocking(&layout, spec)
            .await
            .map_err(|e| fail(self.owner_io_error("cannot make the run's directories", &e)))?;
        trees::prepare_space(&live.maint, spec.space_id, uid)
            .await
            .map_err(|e| fail(self.maint_error("the space's data directory", e)))?;
        trees::prepare_run(&live.maint, &run, uid)
            .await
            .map_err(|e| fail(self.maint_error("the run's directories", e)))?;
        if spec.work_path.is_some() {
            // The working copy (with the values of the parameters) crosses
            // into the run's tree, the space's own; the Hub's copy goes.
            let mut limits = self.settings.bundle_limits;
            limits.max_entries = limits.max_entries.saturating_add(1);
            limits.max_bytes = limits.max_bytes.saturating_add(1 << 20);
            live.maint
                .cross_in(
                    &layout.run_work(spec.run_id),
                    &Tree::RunTree(run.clone(), false),
                    (uid, uid),
                    limits,
                    CROSSING_LIMIT,
                )
                .await
                .map_err(|e| fail(self.maint_error("the run's working copy", e)))?;
            let work = layout.run_work(spec.run_id);
            maint::blocking(move || runs::remove_tree(&work))
                .await
                .map_err(|e| fail(self.maint_error("the Hub's copy of the run's work", e)))?
                .map_err(|e| fail(self.owner_io_error("cannot remove the Hub's copy", &e)))?;
        } else {
            let id = spec.instance_id.to_string();
            trees::prepare_bundles(&live.maint, spec.space_id)
                .await
                .map_err(|e| fail(self.maint_error("the space's bundles", e)))?;
            live.maint
                .run_ok(
                    &MaintOp::Mkdir {
                        name: id.clone(),
                        uid: RUNTIME_ID,
                        gid: RUNTIME_ID,
                        mode: 0o755,
                    },
                    &Tree::Bundles(spec.space_id),
                    None,
                    trees::SHORT_LIMIT,
                )
                .await
                .map_err(|e| fail(self.maint_error("the run's bundle", e)))?;
            live.maint
                .cross_in(
                    &spec.bundle_path,
                    &Tree::Bundle(spec.space_id, id),
                    (RUNTIME_ID, RUNTIME_ID),
                    self.settings.bundle_limits,
                    super::BUNDLE_LIMIT,
                )
                .await
                .map_err(|e| fail(self.maint_error("the run's bundle", e)))?;
        }
        // The runtime directory, the environment file and the Hub socket
        // directory with the log's socket.
        let pairs = self.run_pairs(spec);
        let env: BTreeMap<String, String> = spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), translate(&pairs, v)))
            .collect();
        let (run_i, run_h, id, runtime_uid, hub_uid) = (
            self.host.trees.run_i.clone(),
            self.host.trees.run_h.clone(),
            spec.instance_id.to_string(),
            live.runtime.0,
            self.host.hub.0,
        );
        maint::blocking(move || -> std::io::Result<()> {
            let dir = rundir::make_run_dir(&run_i, &id, runtime_uid, host, hub_uid)?;
            rundir::write_env(dir.as_fd(), &env, host)?;
            rundir::make_socket_dir(&run_h, &id, runtime_uid, host)?;
            std::fs::write(run_h.join(&id).join(DEADLINE_NOTE), b"")?;
            Ok(())
        })
        .await
        .map_err(|e| fail(self.maint_error("the run's runtime directory", e)))?
        .map_err(|e| fail(self.owner_io_error("cannot make the run's runtime directory", &e)))?;
        self.listen_for_log(spec.run_id, &spec.instance_id, host)
            .await
            .map_err(fail)?;
        let mut plan = self.run_plan(
            spec,
            &live.hub_label,
            &found_image.id,
            image_env(&found_image.config.env),
            uid,
        );
        super::volumes::add_to_plan(&mut plan, volumes);
        self.volumes_still_there(&spec.volumes)
            .await
            .map_err(fail)?;
        self.not_removing(spec.space_id).map_err(fail)?;
        let created = match live.client.create(&plan).await {
            Ok(created) => created,
            Err(e) => {
                let left = matches!(e, ApiError::LeftOver { .. }).then(|| plan.name.clone());
                return Err((
                    self.create_error(&live.client, "the run's container was not made", &plan, &e)
                        .await,
                    left,
                ));
            }
        };
        let made = Some(created.id.clone());
        let started = async {
            live.client
                .init(&created.id)
                .await
                .map_err(|e| self.api_error("the run's container was not initialised", &e))?;
            let found = live
                .client
                .inspect(&created.id)
                .await
                .map_err(|e| self.api_error("the run's container cannot be inspected", &e))?;
            let differences =
                drift::differences(&found, &live.info, &plan, &live.service, live.setup);
            if !differences.is_empty() {
                let shown: Vec<String> = differences.iter().map(ToString::to_string).collect();
                tracing::warn!(
                    backend = %self.name(),
                    run = %spec.run_id,
                    "the runtime made the run's container other than asked: {}",
                    shown.join("; ")
                );
                let mut what: Vec<&str> = differences.iter().map(|d| d.what).collect();
                what.dedup();
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!(
                        "the runtime made the run's container other than asked, and it was \
                         deleted before it started: {} differ (the Hub's log has the values)",
                        what.join(", ")
                    ),
                ));
            }
            self.not_removing(spec.space_id)?;
            // While the sources are untried, one container at a time is
            // started and tested (C150(3), C151(1)).
            *test = self.test_turn(test.take()).await?;
            // The wait may have been long: asked again (C152).
            self.not_removing(spec.space_id)?;
            // From here on the run counts as started, whatever Podman
            // answers or a later Hub finds (C153(1)).
            self.note_file(spec.run_id, STARTED, Vec::new()).await?;
            let test = test.as_ref();
            live.client
                .start(&created.id)
                .await
                .map_err(|e| self.api_error("the run's container was not started", &e))?;
            if let Some(test) = test {
                test.ran();
            }
            match self
                .after_start(live, &plan.name, &created.id, test)
                .await?
            {
                None => Ok(()),
                // The container started, and the check after the start
                // refused the runtime: marked here, it is stopped by the
                // caller, which drops the mark if it cannot (C146(4)).
                // The test of a refusal that stands has its own mark: it
                // uses no attempt of its run (C149(1)).
                Some(refusal) if test.is_some() => Err(crate::error::mark_test_refused(
                    refusal,
                    &self.settings.name,
                )),
                Some(refusal) => Err(crate::error::mark_started_refused(
                    refusal,
                    &self.settings.name,
                )),
            }
        }
        .await;
        started.map_err(|e| (e, made))
    }

    /// Removes what the kind made for a run, in an order that keeps the
    /// note until the rest is gone: the container (`made`, or the run's
    /// name), its log server, its runtime and socket directories, its
    /// trees and copy, the Hub's scratch, then the note. The first failure
    /// stops it and is answered; what is left stays named by the note.
    ///
    /// With `keep_note`, the note directory stays, and the run's end is
    /// stored in it as lost once the container's deletion answered: the
    /// record of a start that failed after its mark (C154(1)). The run's
    /// scratch directory in the Hub's data stays with it (C156(1)).
    async fn remove_run_parts(
        &self,
        live: &Live,
        note: &RunNote,
        made: Option<&str>,
        keep_note: bool,
    ) -> Result<()> {
        let name = container_name(&note.instance);
        let target = made.map_or(name.clone(), str::to_owned);
        match live.client.delete(&target).await {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
            Err(e) => return Err(self.api_error("the run's container was not deleted", &e)),
        }
        if made.is_some() {
            match live.client.delete(&name).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                Err(e) => return Err(self.api_error("the run's container was not deleted", &e)),
            }
        }
        if keep_note {
            // Nothing of the run runs any more.
            let run = RunRef {
                run_id: note.run,
                instance_id: note.instance.clone(),
            };
            self.store_end(&run, RunStatus::Lost).await;
        }
        self.stop_log(note.run).await;
        {
            let mut lifetimes = lock(&self.lifetimes);
            lifetimes.owners.remove(&note.instance);
            lifetimes.cgroups.remove(&name);
            lifetimes.oom.remove(&name);
        }
        let id = note.instance.to_string();
        let run_i = self.host.trees.run_i.clone();
        let _ = maint::blocking(move || rundir::remove_env(&run_i.join(&id))).await;
        self.remove_run_dir(live, note.instance.as_str()).await;
        if std::fs::symlink_metadata(self.host.trees.run_i.join(note.instance.as_str())).is_ok() {
            return Err(Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                "the run's runtime directory could not be removed; housekeeping tries again",
            ));
        }
        Backend::remove_hub_socket_dir(self, &note.instance).await?;
        trees::remove_run(&live.maint, &note.run.to_string(), CROSSING_LIMIT)
            .await
            .map_err(|e| self.maint_error("the run's directories", e))?;
        if note.bundle_copy {
            live.maint
                .run_ok(
                    &MaintOp::Remove {
                        name: note.instance.to_string(),
                    },
                    &Tree::Bundles(note.space),
                    None,
                    trees::SHORT_LIMIT,
                )
                .await
                .map_err(|e| self.maint_error("the run's bundle", e))?;
        }
        if keep_note {
            // The run's scratch directory stays beside the kept note:
            // the Hub's sweep of left runs finds runs by it, and so
            // reaches the note when the removal the Hub asks for after
            // it stored the end is not done (C156(1)).
            return Ok(());
        }
        let (layout, run) = (self.settings.layout.clone(), note.run);
        maint::blocking(move || runs::remove_scratch(&layout, run))
            .await
            .map_err(|e| self.maint_error("the run's scratch", e))?
            .map_err(|e| io_error("cannot remove the run's directory", &e))?;
        let (data, run) = (self.data_dir(), note.run);
        maint::blocking(move || remove_note_dir(&data, run))
            .await
            .map_err(|e| self.maint_error("the run's note", e))?
            .map_err(|e| io_error("cannot remove the run's note", &e))
    }

    pub(super) async fn run_status_kind(&self, run: &RunRef) -> Result<RunStatus> {
        let data = self.data_dir();
        let id = run.run_id;
        let stored = maint::blocking(move || read_json::<RunStatus>(&data, id, END))
            .await
            .map_err(|e| self.maint_error("the run's note", e))?
            .map_err(|e| self.note_unreadable(run.run_id, END, &e))?;
        if let Some(stored) = stored {
            return Ok(stored);
        }
        let note = self.note_of(run.run_id).await?;
        let name = container_name(&run.instance_id);
        if note.is_none() && self.live().is_err() {
            // Nothing of the run was made here; the backend is not
            // established, and knows no run under these ids.
            return Ok(RunStatus::Lost);
        }
        let live = self.live()?;
        let starting = lock(&self.lifetimes).starting.contains_key(&name);
        let found = match live.client.inspect(&name).await {
            Ok(found) => found,
            Err(ApiError::Status { code: 404, .. }) if starting => {
                return Err(crate::error::busy("run", "the run is being started"));
            }
            // Podman does not know its container, and no end was stored:
            // gone only when the scope noted for it is empty or gone, or
            // none was noted (it never ran); while that cannot be told,
            // not decided (C97, C139(5)).
            Err(ApiError::Status { code: 404, .. }) => {
                return self.not_found(run, note.is_some()).await;
            }
            Err(e) => return Err(self.api_error("the run's state is not known", &e)),
        };
        if found.config.labels.get(RUN_LABEL) != Some(&run.run_id.to_string()) {
            return Err(Error::new(
                ErrorCode::RunLost,
                format!(
                    "the container of the instance id of run `{run}` is not the run's: this \
                     backend knows no run under these ids"
                ),
            ));
        }
        let status = found.state.status.as_deref();
        if matches!(status, Some("created" | "configured" | "initialized")) {
            if starting {
                return Err(crate::error::busy("run", "the run is being started"));
            }
            // Podman shows these states also of a container that ran,
            // once its own state was lost (a restart of the host): the
            // kind's mark says which it is, not Podman (C153(2)).
            if note.as_ref().is_some_and(|note| note.marks_start)
                && self.started(run.run_id).await? == Started::Maybe
            {
                return Ok(RunStatus::Lost);
            }
            let ended = RunStatus::SetupFailed {
                message: "the run's container was made and never started".to_owned(),
            };
            return Ok(self.store_end(run, ended).await);
        }
        if !not_running(status) {
            return self.going(&live, run, note.as_ref(), &found).await;
        }
        // Ended: its end, from Podman's state and the notes.
        let owner = match &note {
            Some(note) => self.space_host(&live, note.space).await.ok(),
            None => None,
        };
        let claims = owner.and_then(|owner| {
            let dir = self.host.trees.run_i.join(run.instance_id.as_str());
            std::fs::File::open(&dir)
                .ok()
                .and_then(|d| maint::claims(d.as_fd(), rundir::EXIT_FILE, owner))
        });
        // The scope may still be there to read its kills for memory.
        self.note_cgroup(&live, &name, &found);
        let seen = lock(&self.lifetimes).oom.get(&name).copied().unwrap_or(0);
        let data = self.data_dir();
        let id = run.run_id;
        let noted = maint::blocking(move || noted_kills(&data, id))
            .await
            .map_err(|e| self.maint_error("the run's note", e))?
            .map_err(|e| self.note_unreadable(run.run_id, OOM, &e))?;
        let notes = EndNotes {
            stopped: self.has_note_file(run.run_id, STOP).await,
            limit: self.has_note_file(run.run_id, LIMIT).await,
            seen_kills: seen.max(noted),
            timeout: note.as_ref().map(|n| Duration::from_millis(n.timeout_ms)),
            deadline_came: written_deadline(&self.host.trees.run_h.join(run.instance_id.as_str()))
                .is_some_and(|at| {
                    let boot = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
                    moving_deadline_came(
                        at,
                        found.state.finished_at.as_deref().and_then(epoch_nanos),
                        now_nanos(),
                        Duration::new(
                            u64::try_from(boot.tv_sec).unwrap_or(0),
                            u32::try_from(boot.tv_nsec).unwrap_or(0),
                        ),
                    )
                }),
        };
        let ended = run_end(&found, claims, notes);
        if note.is_some() {
            Ok(self.store_end(run, ended).await)
        } else {
            Ok(ended)
        }
    }

    /// What a run's end is decided from, as text for a report of a failed
    /// check (C139(6)): Podman's raw state (status, `StartedAt`,
    /// `FinishedAt`, `ExitCode`, `OOMKilled`), whether the shim's record
    /// could be read as claims (and what it claims), and the Hub's notes.
    /// It decides nothing and stores nothing.
    pub async fn run_evidence(&self, run: &RunRef) -> String {
        let mut said = Vec::new();
        let name = container_name(&run.instance_id);
        let note = self.note_of(run.run_id).await;
        match self.live() {
            Err(e) => said.push(format!("not established: {}", e.message)),
            Ok(live) => match live.client.inspect(&name).await {
                Ok(found) => {
                    let st = &found.state;
                    said.push(format!(
                        "podman: status {:?}, StartedAt {:?}, FinishedAt {:?}, ExitCode {:?}, OOMKilled {:?}, ran {:?}",
                        st.status,
                        st.started_at,
                        st.finished_at,
                        st.exit_code,
                        st.oom_killed,
                        ran_for(&found)
                    ));
                    let owner = match &note {
                        Ok(Some(n)) => self.space_host(&live, n.space).await.ok(),
                        _ => None,
                    };
                    let dir = self.host.trees.run_i.join(run.instance_id.as_str());
                    let claims = match (owner, std::fs::File::open(&dir)) {
                        (None, _) => "no owner known".to_owned(),
                        (_, Err(e)) => format!("its directory cannot be opened: {e}"),
                        (Some(owner), Ok(d)) => {
                            match openseat_shim::exit::read_claims(
                                d.as_fd(),
                                rundir::EXIT_FILE,
                                owner,
                            ) {
                                Ok(record) => format!("{record:?}"),
                                Err(e) => format!("unreadable: {e}"),
                            }
                        }
                    };
                    said.push(format!("the shim's record as claims: {claims}"));
                }
                Err(e) => said.push(format!("podman: {e}")),
            },
        }
        let data = self.data_dir();
        let id = run.run_id;
        let kills = maint::blocking(move || noted_kills(&data, id)).await;
        said.push(format!(
            "notes: run {:?}; stopped {}; limit {}; kills {:?}",
            note.map(|n| n.map(|n| n.timeout_ms)),
            self.has_note_file(run.run_id, STOP).await,
            self.has_note_file(run.run_id, LIMIT).await,
            kills.map(|k| k.ok())
        ));
        said.join("; ")
    }

    /// Whether the run's own directory (its working copy and output) is
    /// still in the runtime's data tree, asked of maintenance: the Hub's
    /// user cannot look there itself. For checks (C139(9)).
    pub async fn run_tree_left(&self, run: RunId) -> Result<bool> {
        let live = self.live()?;
        let found = live
            .maint
            .run(
                &MaintOp::Owns {
                    name: run.to_string(),
                    // Any owner: a directory of another is still there.
                    uid: RUNTIME_ID,
                    gid: RUNTIME_ID,
                    children: Vec::new(),
                },
                &Tree::Category(spec::Category::Runs),
                None,
                trees::SHORT_LIMIT,
            )
            .await
            .map_err(|e| self.maint_error("the run's directories", e))?;
        match found.status {
            Some(maint::status::NOTHING) => Ok(false),
            Some(maint::status::AS_ASKED | maint::status::SOMETHING_ELSE) => Ok(true),
            other => Err(Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                format!(
                    "whether the run's directory is there cannot be told: status {other:?}{}",
                    found.said_of_memory()
                ),
            )),
        }
    }

    /// A run whose container Podman does not know (C139(5)): lost when
    /// there is no note of its start (nothing was asked here), when its
    /// note says nothing was made, or when the noted scope is empty or
    /// gone; while its scope still holds processes, or cannot be read, or
    /// no scope was noted although a container may have been made (a Hub
    /// stopped before it noted it, a host without the manager's cgroup, a
    /// run of an earlier release), not decided (R5). The runner gives an
    /// undecided run up once its time limit is long past.
    async fn not_found(&self, run: &RunRef, noted: bool) -> Result<RunStatus> {
        Ok(match self.scope_of_gone(run, noted).await? {
            Gone::Lost => RunStatus::Lost,
            Gone::Undecided(why) => {
                return Err(Error::new(ErrorCode::BackendRuntimeUnavailable, why));
            }
        })
    }

    /// What [`Self::not_found`] decides, for the removal as well (R14).
    async fn scope_of_gone(&self, run: &RunRef, noted: bool) -> Result<Gone> {
        if !noted {
            return Ok(Gone::Lost);
        }
        let data = self.data_dir();
        let id = run.run_id;
        let (scope, not_made) = maint::blocking(move || -> std::io::Result<_> {
            Ok((
                read_file(&data, id, SCOPE)?,
                read_file(&data, id, NOT_MADE)?.is_some(),
            ))
        })
        .await
        .map_err(|e| self.maint_error("the run's note", e))?
        .map_err(|e| self.note_unreadable(run.run_id, SCOPE, &e))?;
        // Podman was never asked to start the run's container: nothing
        // of it runs, and no scope is looked for (C153(2)).
        if not_made || self.started(run.run_id).await? == Started::Never {
            return Ok(Gone::Lost);
        }
        let Some(scope) = scope else {
            return Ok(Gone::Undecided(format!(
                "the runtime does not know run `{run}`'s container, and no scope was noted for \
                 it (the Hub may have stopped before it noted one, the host gives none, or an \
                 earlier release started it): whether it still runs cannot be told, and \
                 nothing is decided"
            )));
        };
        let path = String::from_utf8_lossy(&scope).into_owned();
        let root = self.host.cgroup_root.clone();
        let state = maint::blocking(move || lifetime::scope_state(&root, &path, true))
            .await
            .unwrap_or(lifetime::Scope::Unknown);
        Ok(match state {
            lifetime::Scope::Empty => Gone::Lost,
            lifetime::Scope::Populated => Gone::Undecided(format!(
                "the runtime does not know run `{run}`'s container, but its scope still holds \
                 processes: nothing is decided until it is empty"
            )),
            lifetime::Scope::Unknown => Gone::Undecided(format!(
                "the runtime does not know run `{run}`'s container, and whether its scope still \
                 holds processes cannot be told: nothing is decided"
            )),
        })
    }

    /// The error of a note of a run that cannot be read (C139(5)): it
    /// names the file, and what the operator may do.
    fn note_unreadable(&self, run: RunId, file: &str, e: &std::io::Error) -> Error {
        let path = note_dir(&self.data_dir(), run).join(file);
        Error::new(
            ErrorCode::BackendRuntimeUnavailable,
            format!(
                "the note {} of run `{run}` cannot be read: {e}. Nothing is decided from it; \
                 if the run is over, remove the run's note directory {} by hand (the space's \
                 removal waits for it)",
                path.display(),
                path.parent().unwrap_or(&path).display()
            ),
        )
    }

    /// Writes the end into the note before it is answered; one that cannot
    /// be written is still answered, and decided again at the next look.
    async fn store_end(&self, run: &RunRef, ended: RunStatus) -> RunStatus {
        let bytes = serde_json::to_vec(&ended).expect("a status is JSON");
        if let Err(e) = self.note_file(run.run_id, END, bytes).await {
            tracing::warn!(backend = %self.name(), run = %run.run_id, "{}", e.message);
        }
        ended
    }

    /// A run whose container is going: its scope noted, its log served
    /// (again, after a restart of the Hub), and, long past its time limit,
    /// ended by the Hub.
    async fn going(
        &self,
        live: &Live,
        run: &RunRef,
        note: Option<&RunNote>,
        found: &ContainerInspect,
    ) -> Result<RunStatus> {
        let name = container_name(&run.instance_id);
        let Some(note) = note else {
            self.note_cgroup(live, &name, found);
            return Ok(RunStatus::Running);
        };
        let _ = self.note_scope(live, run.run_id, &name, Some(found)).await;
        if !lock(&self.run_logs).contains_key(&run.run_id) {
            match self.space_host(live, note.space).await {
                Ok(host) => {
                    if let Err(e) = self
                        .listen_for_log(run.run_id, &run.instance_id, host)
                        .await
                    {
                        tracing::warn!(backend = %self.name(), run = %run.run_id, "{}", e.message);
                    }
                }
                Err(e) => {
                    tracing::warn!(backend = %self.name(), run = %run.run_id, "{}", e.message);
                }
            }
        }
        let limit = Duration::from_millis(note.timeout_ms)
            .saturating_add(SHIM_GRACE)
            .saturating_add(LIMIT_MARGIN);
        let past = found
            .state
            .started_at
            .as_deref()
            .and_then(epoch_nanos)
            .is_some_and(|started| now_nanos() - started > limit.as_nanos() as i128);
        if past {
            self.note_file(run.run_id, LIMIT, Vec::new()).await?;
            match live.client.kill(&name, 9).await {
                Ok(())
                | Err(ApiError::Status {
                    code: 404 | 409, ..
                }) => {}
                Err(e) => return Err(self.api_error("the run was not ended at its limit", &e)),
            }
        }
        Ok(RunStatus::Running)
    }

    /// [`started_of`], for this backend's data directory.
    async fn started(&self, run: RunId) -> Result<Started> {
        let data = self.data_dir();
        maint::blocking(move || started_of(&data, run))
            .await
            .map_err(|e| self.maint_error("the run's note", e))?
            .map_err(|e| self.note_unreadable(run, NOTE, &e))
    }

    /// Whether anything of the run was started, from the kind's own
    /// record and nothing else (C153(2)). `false` with no note: nothing
    /// was made. `false` with a note that says the mark of the start is
    /// written, and no mark: Podman was never asked to start the run's
    /// container, whatever was made by then (nothing, the working copy,
    /// a container). The caller removes what is left and may start the
    /// run again. `true` with the mark, and with a note of an earlier
    /// build. `None` where the note cannot be read.
    pub(super) async fn run_was_started_kind(&self, run: &RunRef) -> Option<bool> {
        match self.started(run.run_id).await.ok()? {
            Started::NoNote | Started::Never => Some(false),
            Started::Maybe => Some(true),
        }
    }

    pub(super) async fn stop_run_kind(&self, run: &RunRef, grace: Duration) -> Result<()> {
        let asked = tokio::time::Instant::now();
        let note = self.note_of(run.run_id).await?;
        if note.is_none() && self.live().is_err() {
            return Ok(());
        }
        let live = self.live()?;
        let name = container_name(&run.instance_id);
        let found = match live.client.inspect(&name).await {
            Ok(found) => found,
            Err(ApiError::Status { code: 404, .. }) => return Ok(()),
            Err(e) => return Err(self.api_error("the run cannot be looked up", &e)),
        };
        if found.config.labels.get(RUN_LABEL) != Some(&run.run_id.to_string())
            || not_running(found.state.status.as_deref())
        {
            return Ok(());
        }
        // Noted before the signal: the end is read as the stop's.
        self.note_file(run.run_id, STOP, Vec::new()).await?;
        self.end_within(&live, &name, grace, asked).await
    }

    pub(super) async fn finish_run_kind(&self, run: &RunRef, keep: bool) -> Result<RunFinished> {
        let data = self.data_dir();
        let id = run.run_id;
        let stored = maint::blocking(move || read_json::<RunFinished>(&data, id, FINISHED))
            .await
            .map_err(|e| self.maint_error("the run's note", e))?
            .map_err(|e| self.note_unreadable(run.run_id, FINISHED, &e))?;
        if let Some(mut stored) = stored {
            // R1: the output recorded as taken was handed over: the
            // runner moved it to its place. Answering its old path again
            // would have a restarted runner replace the published output
            // with nothing; there is no output left to take.
            if let OutputTree::Accepted { path, .. } = &stored.output {
                let path = path.clone();
                let gone = maint::blocking(move || {
                    matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                })
                .await
                .unwrap_or(false);
                if gone {
                    stored.output = OutputTree::None;
                }
            }
            return Ok(stored);
        }
        let deadline = tokio::time::Instant::now() + FINISH_WAIT;
        let mut status = self.run_status_kind(run).await?;
        while status == RunStatus::Running {
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorCode::RunLost,
                    format!("run `{run}` is still running; a run is finished after it ended"),
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            status = self.run_status_kind(run).await?;
        }
        let note = self.note_of(run.run_id).await?;
        let layout = self.settings.layout.clone();
        let output_dir = layout.run_output(run.run_id);
        let Some(note) = note else {
            // Nothing of the run is the kind's.
            let out = output_dir.clone();
            let _ = maint::blocking(move || runs::remove_tree(&out)).await;
            return Ok(RunFinished {
                status,
                output: OutputTree::None,
            });
        };
        let live = self.live()?;
        if !self.stop_log(run.run_id).await {
            // No server of this object's saw the run's end: it ended while
            // no Hub read its log, and its last lines may be missing (R7).
            let log = runs::run_log(&self.settings.layout, run.run_id);
            let _ = maint::blocking(move || -> std::io::Result<()> {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new().append(true).open(&log)?;
                write!(file, "{}", unread_line("the run's end, found at"))
            })
            .await;
        }
        let succeeded = matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Success,
                ..
            }
        );
        // Whether there is an output to take is the kind's tree's to say,
        // not the Hub's directory's, which a take cut off may have left
        // removed (R6).
        let there = keep && succeeded && self.run_tree_left(run.run_id).await?;
        let output = if there {
            self.take_output(&live, run.run_id, &output_dir).await?
        } else {
            let out = output_dir.clone();
            maint::blocking(move || runs::remove_tree(&out))
                .await
                .map_err(|e| self.maint_error("the run's output", e))?
                .map_err(|e| io_error("cannot remove the run's output", &e))?;
            OutputTree::None
        };
        // The record that the output was taken, whole and synced, before
        // the run's own tree goes (C139(1)): a Hub that stops before it
        // takes the output again from the tree; one that stops after it
        // answers this record, and `remove_run` removes the tree.
        let finished = RunFinished { status, output };
        let bytes = serde_json::to_vec(&finished).expect("a finish is JSON");
        self.note_file(run.run_id, FINISHED, bytes).await?;
        let work = layout.run_work(run.run_id);
        let _ = maint::blocking(move || runs::remove_tree(&work)).await;
        if let Err(e) = trees::remove_run(&live.maint, &note.run.to_string(), CROSSING_LIMIT).await
        {
            let e = self.maint_error("the run's directories", e);
            tracing::warn!(
                backend = %self.name(),
                run = %run.run_id,
                "the run's tree is left for its removal: {}",
                e.message
            );
        }
        Ok(finished)
    }

    /// Crosses the run's output out into the Hub's output directory
    /// `into`, made empty first, and checks it there by the Hub's rules.
    async fn take_output(&self, live: &Live, run: RunId, into: &Path) -> Result<OutputTree> {
        let limits = self.settings.output_limits;
        let fresh = into.to_path_buf();
        maint::blocking(move || -> std::io::Result<()> {
            use std::os::unix::fs::DirBuilderExt;
            runs::remove_tree(&fresh)?;
            std::fs::DirBuilder::new().mode(0o700).create(&fresh)
        })
        .await
        .map_err(|e| self.maint_error("the run's output", e))?
        .map_err(|e| self.owner_io_error("cannot make the run's output directory", &e))?;
        let crossing = openseat_shim::Limits {
            max_bytes: limits.size,
            max_entries: limits.files.saturating_add(OUTPUT_OTHER_ENTRIES),
            max_depth: openseat_shim::DEPTH_CEILING,
        };
        let crossed = live
            .maint
            .cross_out(
                &Tree::RunTree(run.to_string(), true),
                into,
                crossing,
                CROSSING_LIMIT,
            )
            .await;
        let gone = |out: PathBuf| async move {
            let _ = maint::blocking(move || runs::remove_tree(&out)).await;
        };
        // A fault of the Hub's side leaves the output directory there and
        // empty, so that finishing again takes the output again (C139(1),
        // (4)): the run's own tree is still there.
        // A failure of it is said (R6): the error names it as well.
        let emptied = |out: PathBuf| async move {
            match maint::blocking(move || -> std::io::Result<()> {
                use std::os::unix::fs::DirBuilderExt;
                runs::remove_tree(&out)?;
                std::fs::DirBuilder::new().mode(0o700).create(&out)
            })
            .await
            {
                Ok(Ok(())) => String::new(),
                Ok(Err(e)) => format!(" (and the Hub's output directory was not made again: {e})"),
                Err(e) => format!(" (and the Hub's output directory was not made again: {e})"),
            }
        };
        let kept = format!(
            "the run's output is kept in the kind's tree `{}/data/runs/{run}/output` for the \
             next try",
            openseat_types::podman::DATA_ROOT
        );
        match crossed {
            Ok(_) => {}
            // The packer's or the unpacker's kind, a typed field, tells a
            // refusal of the content from one at a limit, and both from a
            // fault of reading or writing, which is the Hub's (C139(4)).
            Err(MaintError::Transfer(TransferError::Refused(refusal))) => {
                let also = if refusal.kind == RefusalKind::Io {
                    emptied(into.to_path_buf()).await
                } else {
                    gone(into.to_path_buf()).await;
                    String::new()
                };
                let reason = format!("the run's output was refused: {refusal}");
                return match refusal.kind {
                    RefusalKind::Limit => Ok(OutputTree::TooLarge { reason }),
                    RefusalKind::Content => Ok(OutputTree::Refused { reason }),
                    RefusalKind::NoSpace => Ok(OutputTree::NoSpace {
                        reason: format!(
                            "the disk or the Hub's quota was full while the run's output was \
                             copied for the Hub: {refusal}"
                        ),
                    }),
                    RefusalKind::Io => Err(Error::new(
                        ErrorCode::BackendRuntimeUnavailable,
                        format!(
                            "the run's output could not be copied for the Hub ({refusal}); this \
                             is the Hub's side, not the output's, and finishing the run again \
                             tries again; {kept}{also}"
                        ),
                    )),
                };
            }
            Err(MaintError::Transfer(TransferError::Io(e)))
                if e.kind() == std::io::ErrorKind::StorageFull =>
            {
                gone(into.to_path_buf()).await;
                return Ok(OutputTree::NoSpace {
                    reason: "the disk or the Hub's quota was full while the run's output was \
                             copied for the Hub"
                        .to_owned(),
                });
            }
            Err(e) => {
                let also = emptied(into.to_path_buf()).await;
                let mut e = self.maint_error("the run's output", e);
                e.message = format!("{}; {kept}{also}", e.message);
                return Err(e);
            }
        }
        let checked = into.to_path_buf();
        match maint::blocking(move || runs::check_hub_copy(&checked, limits))
            .await
            .map_err(|e| self.maint_error("the run's output", e))?
        {
            Ok(tree) => Ok(tree),
            // The Hub's own reading of its own copy (R4): its fault.
            Err(e) => {
                let also = emptied(into.to_path_buf()).await;
                Err(Error::new(
                    ErrorCode::BackendRuntimeUnavailable,
                    format!(
                        "the Hub could not read its copy of the run's output ({e}); this is the \
                         Hub's side, not the output's, and finishing the run again tries again; \
                         {kept}{also}"
                    ),
                ))
            }
        }
    }

    /// Removes a run's parts (C139(5)): the container looked at is the one
    /// the run's own note names (the caller's instance id is used only
    /// when there is no note), and it is acted on only when its labels
    /// name the run and it is not running.
    pub(super) async fn remove_run_kind(&self, run: &RunRef) -> Result<()> {
        let note = self.note_of(run.run_id).await?;
        let live = match (self.live(), &note) {
            (Ok(live), _) => live,
            // Nothing of the run was made here.
            (Err(_), None) => return Ok(()),
            (Err(e), Some(_)) => return Err(e),
        };
        let instance = note
            .as_ref()
            .map_or_else(|| run.instance_id.clone(), |n| n.instance.clone());
        let name = container_name(&instance);
        // Nothing is taken from under a start of the run that is under
        // way in this process (C154).
        if lock(&self.lifetimes).starting.contains_key(&name) {
            return Err(crate::error::busy("run", "the run is being started"));
        }
        let found = match live.client.inspect(&name).await {
            Ok(found) => Some(found),
            Err(ApiError::Status { code: 404, .. }) => None,
            Err(e) => return Err(self.api_error("the run cannot be looked up", &e)),
        };
        let ours = found
            .as_ref()
            .is_some_and(|f| f.config.labels.get(RUN_LABEL) == Some(&run.run_id.to_string()));
        if let Some(found) = &found
            && ours
            && !not_running(found.state.status.as_deref())
        {
            return Err(Error::new(
                ErrorCode::RunLost,
                format!("run `{run}` is still running; stop it first"),
            ));
        }
        let note = match note {
            Some(note) => note,
            // No note: only a container of this run's, if one is there
            // (the note is removed last, so this is what a removal that
            // was cut off after it left).
            None => {
                if ours {
                    match live.client.delete(&name).await {
                        Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                        Err(e) => {
                            return Err(self.api_error("the run's container was not deleted", &e));
                        }
                    }
                }
                // What a removal of the note that was cut off left
                // under its other name, and files without a note under
                // the run's id, go too (C156).
                let (data, id) = (self.data_dir(), run.run_id);
                return maint::blocking(move || remove_note_dir(&data, id))
                    .await
                    .map_err(|e| self.maint_error("the run's note", e))?
                    .map_err(|e| io_error("cannot remove the run's note", &e));
            }
        };
        if found.is_none() && !self.has_note_file(run.run_id, END).await {
            // Podman does not know the container: its trees are removed
            // only when the run is surely over, as `not_found` decides it
            // (R14); a run whose scope still holds processes keeps them.
            if let Gone::Undecided(why) = self.scope_of_gone(run, true).await? {
                return Err(Error::new(
                    ErrorCode::BackendRuntimeUnavailable,
                    format!("{why}; the run's trees are not removed"),
                ));
            }
        }
        if found.is_some() && !ours {
            // Another container has the instance id the note names: never
            // touched.
            return Err(Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!(
                    "the container `{name}` named by run `{run}`'s note is not the run's (its \
                     labels name no such run): nothing is removed"
                ),
            ));
        }
        self.remove_run_parts(&live, &note, None, false).await
    }

    /// The space's runs, at its removal (C138(9)): their containers,
    /// runtime and socket directories and trees were removed with the
    /// space's (by its label and ids); what is left of each is the Hub's:
    /// its log server, its scratch, and its note, which goes last.
    pub(super) async fn remove_runs_of_space(&self, _live: &Live, space: SpaceId) -> Result<()> {
        for run in self.runs_of_space(space).await? {
            let note = self.note_of(run).await?;
            if note.as_ref().is_some_and(|n| n.space != space) {
                continue;
            }
            self.stop_log(run).await;
            if let Some(note) = &note {
                let name = container_name(&note.instance);
                let mut lifetimes = lock(&self.lifetimes);
                lifetimes.owners.remove(&note.instance);
                lifetimes.cgroups.remove(&name);
                lifetimes.oom.remove(&name);
            }
            let (layout, data) = (self.settings.layout.clone(), self.data_dir());
            maint::blocking(move || -> std::io::Result<()> {
                runs::remove_scratch(&layout, run)?;
                remove_note_dir(&data, run)
            })
            .await
            .map_err(|e| self.maint_error("the space's runs", e))?
            .map_err(|e| io_error("cannot remove what is left of the space's runs", &e))?;
        }
        Ok(())
    }
}

/// The shim's grace between `TERM` and `KILL` at its deadline (its
/// `exec::GRACE`).
const SHIM_GRACE: Duration = Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use super::*;

    /// [C151(2)] The packaged unit sets the Hub's file mask to 077. The
    /// file the run's user reads is still made with mode 0644. The mask is
    /// set in a child process, so that it does not reach other tests.
    #[test]
    fn the_deadline_file_is_readable_by_the_run_whatever_the_hub_s_file_mask() {
        use std::os::unix::fs::PermissionsExt;
        const NAME: &str = "podman::kind::runs::tests::the_deadline_file_is_readable_by_the_run_whatever_the_hub_s_file_mask";
        if let Ok(dir) = std::env::var("OPENSEAT_TEST_MASK_DIR") {
            rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
            let dir = Path::new(&dir);
            write_moving_deadline(dir, std::time::Duration::from_secs(77)).unwrap();
            let file = dir.join(DEADLINE_FILE);
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o644, "the mode of the file under a mask of 077");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "boottime 77\n");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env("OPENSEAT_TEST_MASK_DIR", dir.path())
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{}{}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
        assert!(
            String::from_utf8_lossy(&ran.stdout).contains("1 passed"),
            "the child ran the test"
        );
        assert!(dir.path().join(DEADLINE_FILE).exists());
    }

    /// [C151, L-a] Writers do not share a temporary file: many at once
    /// leave one complete file and nothing else.
    #[test]
    fn writers_of_the_deadline_file_at_once_leave_one_file_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for n in 0..8u64 {
                let path = dir.path();
                scope.spawn(move || {
                    for k in 0..50u64 {
                        write_moving_deadline(path, std::time::Duration::from_secs(n * 100 + k))
                            .unwrap();
                    }
                });
            }
        });
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![DEADLINE_FILE.to_owned()]);
        let text = std::fs::read_to_string(dir.path().join(DEADLINE_FILE)).unwrap();
        assert!(
            text.starts_with("boottime ") && text.ends_with('\n'),
            "{text:?}"
        );
    }

    #[test]
    fn podmans_times_are_read() {
        assert_eq!(epoch_nanos("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            epoch_nanos("1970-01-02T00:00:01.5Z"),
            Some((86_401) * 1_000_000_000 + 500_000_000)
        );
        assert_eq!(
            epoch_nanos("2026-12-06T10:00:00.123456789+01:00"),
            epoch_nanos("2026-12-06T09:00:00.123456789Z")
        );
        let a = epoch_nanos("2024-02-29T23:59:59Z").unwrap();
        let b = epoch_nanos("2024-03-01T00:00:01Z").unwrap();
        assert_eq!(b - a, 2_000_000_000);
        for never in [
            "0001-01-01T00:00:00Z",
            "",
            "2026-12-06",
            "2026-12-06T10:00:00",
            "x026-12-06T10:00:00Z",
        ] {
            assert_eq!(epoch_nanos(never), None, "{never}");
        }
    }

    fn exited(code: i32, oom: bool, ran: (&str, &str)) -> ContainerInspect {
        let mut found = ContainerInspect::default();
        found.state.status = Some("exited".into());
        found.state.exit_code = Some(code);
        found.state.oom_killed = Some(oom);
        found.state.started_at = Some(ran.0.into());
        found.state.finished_at = Some(ran.1.into());
        found
    }

    fn claim(
        f: impl FnOnce(&mut openseat_shim::exit::ExitRecord),
    ) -> Option<openseat_shim::exit::ExitRecord> {
        let mut record = openseat_shim::exit::ExitRecord::default();
        f(&mut record);
        Some(record)
    }

    const SHORT: (&str, &str) = ("2026-12-06T10:00:00Z", "2026-12-06T10:00:01Z");
    const LONG: (&str, &str) = ("2026-12-06T10:00:00Z", "2026-12-06T10:00:09Z");
    /// Just short of a limit of 5 s by Podman's measure (C139(6)).
    const NEARLY: (&str, &str) = ("2026-12-06T10:00:00.300Z", "2026-12-06T10:00:05.100Z");
    /// Podman 4.9's own spelling, with an offset and nanoseconds.
    const PODMANS: (&str, &str) = (
        "2026-12-06T10:00:00.123456789+00:00",
        "2026-12-06T10:00:07.987654321+00:00",
    );
    const UNKNOWN: (&str, &str) = ("0001-01-01T00:00:00Z", "0001-01-01T00:00:00Z");

    fn ended(end: RunEnd, code: i32) -> RunStatus {
        RunStatus::Ended {
            end,
            exit_code: Some(code),
        }
    }

    fn without(end: RunEnd) -> RunStatus {
        RunStatus::Ended {
            end,
            exit_code: None,
        }
    }

    /// [C157(3)] The status of the tree limit is the end `tree_limit`
    /// unless the shim's record says that the limit did not end it: a
    /// workload that exits 251 by itself fails with 251, its own code
    /// kept. A record without the field (an older shim's), or none read,
    /// leaves the status's reading. Mutation caught: 251 read as the tree
    /// limit by the status alone.
    #[test]
    fn the_tree_limit_is_not_the_status_alone_where_the_record_says_no() {
        let limit = EndNotes {
            timeout: Some(Duration::from_secs(5)),
            ..EndNotes::default()
        };
        let code = i32::from(openseat_shim::watch::TREE_LIMIT_STATUS);
        let own = claim(|r| {
            r.status = Some(code);
            r.tree_limit = Some(false);
        });
        assert_eq!(
            run_end(&exited(code, false, SHORT), own, limit),
            ended(RunEnd::Failed, code)
        );
        let hit = claim(|r| {
            r.status = Some(0);
            r.tree_limit = Some(true);
        });
        let older = Some(
            openseat_shim::exit::ExitRecord::parse(
                format!("status={code}\noom_kills=0\ndeadline=false\n").as_bytes(),
            )
            .unwrap(),
        );
        for record in [hit, older, None] {
            assert_eq!(
                run_end(&exited(code, false, SHORT), record, limit),
                without(RunEnd::TreeLimit),
                "{record:?}"
            );
        }
        // The claim with any other status is no tree limit.
        assert_eq!(
            run_end(&exited(3, false, SHORT), hit, limit),
            ended(RunEnd::Failed, 3)
        );
    }

    /// [C112] A run the shim ended at the moving deadline is `Deadline`,
    /// only with the claim, the Hub's own agreement and a kill's status;
    /// the fixed deadline's end stays the time limit's.
    #[test]
    fn the_moving_deadline_ends_a_run_as_deadline() {
        let limit = EndNotes {
            timeout: Some(Duration::from_secs(3600)),
            ..EndNotes::default()
        };
        let moved = Some(openseat_shim::exit::ExitRecord {
            status: Some(143),
            deadline: true,
            moved_deadline: true,
            ..Default::default()
        });
        assert_eq!(
            run_end(&exited(143, false, SHORT), moved, limit),
            RunStatus::Ended {
                end: RunEnd::Deadline,
                exit_code: None
            }
        );
        // A status that is no kill's, or no claim, is no deadline.
        assert_eq!(
            run_end(&exited(3, false, SHORT), moved, limit),
            RunStatus::Ended {
                end: RunEnd::Failed,
                exit_code: Some(3)
            }
        );
        let fixed = moved.map(|c| openseat_shim::exit::ExitRecord {
            moved_deadline: false,
            ..c
        });
        assert_ne!(
            run_end(&exited(143, false, SHORT), fixed, limit),
            RunStatus::Ended {
                end: RunEnd::Deadline,
                exit_code: None
            }
        );
        // No record read, as on a real host: the Hub's own deadline file
        // and Podman's end decide, with a kill's status only.
        let came = EndNotes {
            deadline_came: true,
            ..limit
        };
        assert_eq!(
            run_end(&exited(143, false, SHORT), None, came),
            RunStatus::Ended {
                end: RunEnd::Deadline,
                exit_code: None
            }
        );
        assert_eq!(
            run_end(&exited(3, false, SHORT), None, came),
            RunStatus::Ended {
                end: RunEnd::Failed,
                exit_code: Some(3)
            }
        );
        assert_eq!(
            run_end(&exited(143, false, SHORT), None, limit),
            RunStatus::Ended {
                end: RunEnd::Failed,
                exit_code: Some(143)
            }
        );
    }

    /// [C112] The Hub's deadline had come when the container ended: the
    /// end, a time of day, is carried to the clock from boot by how long
    /// ago it is; an end before the deadline, or one not read, is none.
    #[test]
    fn the_moving_deadline_is_compared_with_the_end_on_the_clock_from_boot() {
        const S: i128 = 1_000_000_000;
        let (wall_now, boot_now) = (5_000 * S, Duration::from_secs(1_000));
        // Ended 10 s ago, at second 990 from boot.
        let finished = Some(wall_now - 10 * S);
        assert!(moving_deadline_came(990, finished, wall_now, boot_now));
        assert!(moving_deadline_came(700, finished, wall_now, boot_now));
        assert!(moving_deadline_came(991, finished, wall_now, boot_now));
        assert!(!moving_deadline_came(992, finished, wall_now, boot_now));
        assert!(!moving_deadline_came(4_000, finished, wall_now, boot_now));
        assert!(!moving_deadline_came(1, None, wall_now, boot_now));
    }

    /// [4.3-H, C139(6)] How a run's container ended, decided from Podman's
    /// state first, the Hub's notes, and the record only where Podman
    /// agrees; one meaning on every kind.
    #[test]
    fn a_runs_end_is_decided_from_podmans_state_and_the_hubs_notes() {
        let limit = EndNotes {
            timeout: Some(Duration::from_secs(5)),
            ..EndNotes::default()
        };
        // Success and failure by Podman's status.
        assert_eq!(
            run_end(&exited(0, false, SHORT), None, limit),
            ended(RunEnd::Success, 0)
        );
        assert_eq!(
            run_end(&exited(3, false, SHORT), None, limit),
            ended(RunEnd::Failed, 3)
        );
        // A record that claims success does not make a failure one.
        let says_ok = claim(|r| r.status = Some(0));
        assert_eq!(
            run_end(&exited(3, false, SHORT), says_ok, limit),
            ended(RunEnd::Failed, 3)
        );
        // Memory: Podman's word, or a kill the Hub read; never the
        // record's claim of a kill, also with 137 (C139(6)).
        assert_eq!(
            run_end(&exited(137, true, SHORT), None, limit),
            without(RunEnd::OomKilled)
        );
        let killed = claim(|r| r.oom_kills = 1);
        assert_eq!(
            run_end(&exited(137, false, SHORT), killed, limit),
            ended(RunEnd::Failed, 137)
        );
        let seen = EndNotes {
            seen_kills: 1,
            ..limit
        };
        assert_eq!(
            run_end(&exited(1, false, SHORT), None, seen),
            without(RunEnd::OomKilled)
        );
        // The time limit by Podman's own times: the shim's deadline ended
        // it with TERM (143) after it ran its limit, with or without a
        // record the Hub can read (the hosted Podman's case).
        for times in [LONG, PODMANS] {
            assert_eq!(
                run_end(&exited(143, false, times), None, limit),
                without(RunEnd::TimedOut),
                "{times:?}"
            );
        }
        assert_eq!(
            run_end(&exited(137, false, LONG), None, limit),
            without(RunEnd::TimedOut)
        );
        // Any status once it ran its limit: the shim was ending it.
        assert_eq!(
            run_end(&exited(0, false, LONG), None, limit),
            without(RunEnd::TimedOut)
        );
        // Within the tolerance: only with TERM or KILL, or the claim.
        assert_eq!(
            run_end(&exited(143, false, NEARLY), None, limit),
            without(RunEnd::TimedOut)
        );
        assert_eq!(
            run_end(&exited(0, false, NEARLY), None, limit),
            ended(RunEnd::Success, 0)
        );
        let deadline = claim(|r| {
            r.deadline = true;
            r.signal = Some(15);
        });
        assert_eq!(
            run_end(&exited(1, false, NEARLY), deadline, limit),
            without(RunEnd::TimedOut)
        );
        // A claim of the deadline before the limit by Podman's times: not.
        assert_eq!(
            run_end(&exited(143, false, SHORT), deadline, limit),
            without(RunEnd::Stopped)
        );
        // Times that cannot be read: the limit is never believed, and the
        // status decides; 0 is a success (C139(6)).
        assert_eq!(
            run_end(&exited(143, false, UNKNOWN), deadline, limit),
            without(RunEnd::Stopped)
        );
        assert_eq!(
            run_end(&exited(0, false, UNKNOWN), deadline, limit),
            ended(RunEnd::Success, 0)
        );
        assert_eq!(
            run_end(&exited(143, false, UNKNOWN), None, limit),
            ended(RunEnd::Failed, 143)
        );
        // The Hub's own end past the limit.
        let hub_ended = EndNotes {
            limit: true,
            ..limit
        };
        assert_eq!(
            run_end(&exited(137, false, UNKNOWN), None, hub_ended),
            without(RunEnd::TimedOut)
        );
        // A stop the Hub asked for.
        let stopped = EndNotes {
            stopped: true,
            ..limit
        };
        assert_eq!(
            run_end(&exited(143, false, SHORT), None, stopped),
            without(RunEnd::Stopped)
        );
        assert_eq!(
            run_end(&exited(137, false, SHORT), None, stopped),
            without(RunEnd::Stopped)
        );
        // A workload that exits 0 after a stop asked: a success, as the
        // service manager reports one.
        assert_eq!(
            run_end(&exited(0, false, SHORT), None, stopped),
            ended(RunEnd::Success, 0)
        );
        // A clean signal the status carries and the record names, whoever
        // sent it; a status of 143 alone is a failure with that code.
        let term = claim(|r| r.signal = Some(15));
        assert_eq!(
            run_end(&exited(143, false, SHORT), term, limit),
            without(RunEnd::Stopped)
        );
        assert_eq!(
            run_end(&exited(143, false, SHORT), None, limit),
            ended(RunEnd::Failed, 143)
        );
        let kill = claim(|r| r.signal = Some(9));
        assert_eq!(
            run_end(&exited(137, false, SHORT), kill, limit),
            ended(RunEnd::Failed, 137)
        );
        // Failed before the command started.
        let failed = claim(|r| {
            r.status = Some(126);
            r.failed = Some(openseat_shim::exit::Failure::Start);
        });
        assert!(matches!(
            run_end(&exited(126, false, SHORT), failed, limit),
            RunStatus::SetupFailed { .. }
        ));
        assert_eq!(
            run_end(&exited(126, false, SHORT), None, limit),
            ended(RunEnd::Failed, 126)
        );
    }

    #[test]
    fn a_note_is_written_whole_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let run = RunId::new();
        let note = RunNote {
            run,
            instance: InstanceId::new(),
            space: SpaceId::new(),
            timeout_ms: 2000,
            bundle_copy: false,
            marks_start: true,
        };
        assert_eq!(read_json::<RunNote>(dir.path(), run, NOTE).unwrap(), None);
        write_file(dir.path(), run, NOTE, &serde_json::to_vec(&note).unwrap()).unwrap();
        assert_eq!(
            read_json::<RunNote>(dir.path(), run, NOTE).unwrap(),
            Some(note)
        );
        assert_eq!(noted_runs(dir.path()).unwrap(), vec![run]);
        std::fs::write(note_dir(dir.path(), run).join(NOTE), b"{").unwrap();
        assert!(read_json::<RunNote>(dir.path(), run, NOTE).is_err());
    }

    /// C154(2): a note directory is removed in one step. What a removal
    /// that was cut off left under the other name goes too, and no file
    /// of the run is left under its id.
    #[test]
    fn a_note_directory_is_renamed_away_and_then_removed() {
        let dir = tempfile::tempdir().unwrap();
        let run = RunId::new();
        remove_note_dir(dir.path(), run).unwrap();
        write_file(dir.path(), run, STARTED, b"").unwrap();
        write_file(dir.path(), run, END, b"{}").unwrap();
        let going = dir.path().join(RUNS_DIR).join(going_name(run));
        std::fs::create_dir(&going).unwrap();
        std::fs::write(going.join(STARTED), b"").unwrap();
        // The other name is no run's: no reader takes it for a note.
        assert_eq!(noted_runs(dir.path()).unwrap(), [run]);
        remove_note_dir(dir.path(), run).unwrap();
        assert!(!note_dir(dir.path(), run).exists());
        assert!(!going.exists());
        assert!(noted_runs(dir.path()).unwrap().is_empty());
        assert_eq!(read_file(dir.path(), run, STARTED).unwrap(), None);
    }

    /// C153(2): whether a run was started is read from its note and its
    /// mark alone. No note: nothing was made. A note that says the mark
    /// is written, without the mark: never started. With the mark:
    /// started. A note of an earlier build, which does not say that the
    /// mark is written, counts as started with or without one.
    #[test]
    fn a_run_was_started_exactly_as_its_note_and_its_mark_say() {
        let dir = tempfile::tempdir().unwrap();
        let run = RunId::new();
        assert_eq!(started_of(dir.path(), run).unwrap(), Started::NoNote);
        let note = RunNote {
            run,
            instance: InstanceId::new(),
            space: SpaceId::new(),
            timeout_ms: 2000,
            bundle_copy: false,
            marks_start: true,
        };
        write_file(dir.path(), run, NOTE, &serde_json::to_vec(&note).unwrap()).unwrap();
        assert_eq!(started_of(dir.path(), run).unwrap(), Started::Never);
        write_file(dir.path(), run, STARTED, &[]).unwrap();
        assert_eq!(started_of(dir.path(), run).unwrap(), Started::Maybe);

        // A note of an earlier build has no such field.
        let earlier = RunId::new();
        let mut old = serde_json::to_value(RunNote {
            run: earlier,
            ..note.clone()
        })
        .unwrap();
        old.as_object_mut().unwrap().remove("marks_start");
        write_file(
            dir.path(),
            earlier,
            NOTE,
            &serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        let read = read_json::<RunNote>(dir.path(), earlier, NOTE)
            .unwrap()
            .unwrap();
        assert!(!read.marks_start);
        assert_eq!(started_of(dir.path(), earlier).unwrap(), Started::Maybe);
        // A note that cannot be read decides nothing.
        std::fs::write(note_dir(dir.path(), run).join(NOTE), b"{").unwrap();
        assert!(started_of(dir.path(), run).is_err());
    }

    /// C139(5): each note file that cannot be read is named with its path
    /// and what to do, for `admin status` and `check`; readable ones are
    /// not.
    #[test]
    fn each_unreadable_note_is_named_with_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let (good, bad) = (RunId::new(), RunId::new());
        for run in [good, bad] {
            let note = RunNote {
                run,
                instance: InstanceId::new(),
                space: SpaceId::new(),
                timeout_ms: 2000,
                bundle_copy: false,
                marks_start: true,
            };
            write_file(dir.path(), run, NOTE, &serde_json::to_vec(&note).unwrap()).unwrap();
            write_file(dir.path(), run, OOM, b"0").unwrap();
        }
        assert_eq!(unreadable_notes(dir.path()), Vec::<String>::new());
        write_file(dir.path(), bad, OOM, b"many").unwrap();
        write_file(dir.path(), bad, END, b"{").unwrap();
        let said = unreadable_notes(dir.path());
        assert_eq!(said.len(), 2, "{said:?}");
        for (file, line) in [(END, &said[0]), (OOM, &said[1])] {
            let path = note_dir(dir.path(), bad).join(file);
            assert!(line.contains(&path.display().to_string()), "{line}");
            assert!(line.contains("remove its directory by hand"), "{line}");
        }
    }
}
