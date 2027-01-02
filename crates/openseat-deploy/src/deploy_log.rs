//! The deployment log: what `openseat deploy` prints while it waits.
//!
//! Every deployment has one file of events under the layout's deployment
//! log directory, one JSON object per line. Each event has an id that
//! counts from 1, so a client that lost its connection asks for what
//! follows the last id it saw. While a deployment runs, its events are
//! also sent to whoever follows it.
//!
//! The ids rise through the file, so a read from an id finds its start by
//! a binary search over the file's bytes, reading only each line's id, and
//! a reader of a long log holds one page of it at a time: neither a read
//! nor a follower loads the whole file.

use crate::util::{internal, io_error};
use openseat_exec::{Capabilities, Established, Protection};
use openseat_types::api::deployments::{
    DeploymentLogEvent, DeploymentState, LineEvent, PhaseEvent, PhaseStatus, ResultEvent,
};
use openseat_types::api::{ErrorBody, LogStream, Phase, SseFrame};
use openseat_types::error::Result;
use openseat_types::id::DeploymentId;
use openseat_types::paths::Layout;
use openseat_types::shared::files as shared_files;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};

/// The longest line kept; a longer one is cut.
pub const MAX_LINE_BYTES: usize = 8 * 1024;
/// The most `line` events one deployment keeps. Phases and the result are
/// always written.
pub const MAX_LINES: u64 = 100_000;
/// How many of the latest lines an error carries as its `log_tail`.
pub const TAIL_LINES: usize = 20;
/// The most of the file, as stored, one page of a follower holds.
pub const FOLLOW_PAGE_BYTES: usize = 1024 * 1024;

/// The protections a backend was established to lack, wholly or in part,
/// for instances or for builds: `Missing` or `Partial`, or left out of its
/// declarations, which counts as missing. A `Pending` one is not.
pub fn missing_or_partial(caps: &Capabilities) -> Vec<Protection> {
    Protection::ALL
        .into_iter()
        .filter(|protection| {
            caps.report(*protection).is_none_or(|report| {
                report.instances.is_missing_or_partial() || report.builds.is_missing_or_partial()
            })
        })
        .collect()
}

/// [`missing_or_partial`], and for a space with jobs (`jobs`), what the
/// backend lacks for runs too (R9).
pub fn missing_or_partial_for(caps: &Capabilities, jobs: bool) -> Vec<Protection> {
    Protection::ALL
        .into_iter()
        .filter(|protection| {
            caps.report(*protection).is_none_or(|report| {
                report.instances.is_missing_or_partial()
                    || report.builds.is_missing_or_partial()
                    || (jobs && report.runs.is_missing_or_partial())
            })
        })
        .collect()
}

fn established(state: &Established) -> String {
    match state {
        Established::Tested => "present (tested)".to_owned(),
        Established::Derived { from } => format!("present ({from})"),
        Established::Partial { limit } => format!("PARTIAL: {limit}"),
        Established::Missing { reason } => format!("MISSING: {reason}"),
        Established::Pending { reason } => format!("PENDING: {reason}"),
    }
}

/// What a deployment on the backend `name` is told (C21): the backend's
/// standing warning when it exists for testing only, which begins with
/// `TESTING ONLY: content is not isolated`, then each protection the
/// backend was established to lack. These lines begin the plan phase of
/// every deployment, whether an environment is built or reused, and are
/// the deployment's `warnings`. A backend with every protection present
/// or pending has none. For a space with jobs (`jobs`), the runs' column
/// counts too, and is named (R9).
pub fn backend_lines(name: &str, caps: &Capabilities, jobs: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if caps.testing_only
        && let Some(warning) = &caps.warning
    {
        lines.push(warning.clone());
    }
    for protection in missing_or_partial_for(caps, jobs) {
        let line = match caps.report(protection) {
            Some(report) if jobs => format!(
                "the backend `{name}` lacks `{protection}`: instances {}; builds {}; runs {}",
                established(&report.instances),
                established(&report.builds),
                established(&report.runs)
            ),
            Some(report) => format!(
                "the backend `{name}` lacks `{protection}`: instances {}; builds {}",
                established(&report.instances),
                established(&report.builds)
            ),
            None => format!("the backend `{name}` does not declare `{protection}`"),
        };
        lines.push(line);
    }
    lines
}

/// One event of a deployment log, with its id.
#[derive(Clone, Debug, PartialEq)]
pub struct LogRecord {
    /// Counts from 1 within one deployment.
    pub id: u64,
    pub event: DeploymentLogEvent,
}

impl LogRecord {
    /// The event as a server-sent event whose `id` is the record's, so
    /// that a browser or the CLI can resume with `Last-Event-ID`.
    pub fn to_frame(&self) -> SseFrame {
        let mut frame = self.event.to_frame();
        frame.id = Some(self.id.to_string());
        frame
    }
}

/// A record as one line of the file.
#[derive(Serialize, Deserialize)]
struct Stored {
    id: u64,
    event: String,
    data: serde_json::Value,
}

#[cfg(test)]
thread_local! {
    /// How many lines this thread decoded whole.
    static DECODED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn decode(line: &str) -> Option<LogRecord> {
    #[cfg(test)]
    DECODED.with(|n| n.set(n.get() + 1));
    let stored: Stored = serde_json::from_str(line).ok()?;
    let frame = SseFrame {
        event: stored.event,
        data: stored.data.to_string(),
        id: None,
    };
    let event = DeploymentLogEvent::from_frame(&frame).ok()??;
    Some(LogRecord {
        id: stored.id,
        event,
    })
}

/// An event that waits to be written to the file and sent.
struct Queued {
    record: LogRecord,
    /// The event as one line of the file.
    line: Vec<u8>,
    /// The event is written alone and the file is synced after it: the
    /// result, and the line [`END_BEGUN`] (stage 5, C127(3)).
    sync: bool,
    /// For tests: the file refuses this event
    /// ([`DeployLog::refuse_after`]).
    refused: bool,
}

struct LiveState {
    /// Closed by a guarded thread when the log is forgotten.
    file: shared_files::Handle,
    next_id: u64,
    lines: u64,
    tail: VecDeque<String>,
    /// Whether the result was asked for: nothing is taken after it.
    asked: bool,
    /// The events not yet written, in the order of their ids. Whoever
    /// writes takes them from the front ([`drain`]).
    queue: VecDeque<Queued>,
    /// The bytes of the lines in the queue.
    queued_bytes: usize,
    /// Lines that came while the queue was full and were left out.
    left_out: u64,
    /// Whether somebody writes what the queue holds now.
    writing: bool,
    /// Whether a task was started to write and has not begun.
    started: bool,
    /// Whether the writer was closed while events waited: it is
    /// forgotten once they are written.
    closed: bool,
    /// For tests: how many more records the file takes before every
    /// write is refused, as when a file system fills up.
    takes: Option<u64>,
}

/// How far the writing of a log has come.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Progress {
    /// The id of the last event that was written or given up, and sent.
    done: u64,
    /// Whether the result is in the file and the file was synced, once
    /// the result was tried.
    result: Option<bool>,
    /// The id of the last event that is not in the file: its write
    /// failed or was not begun. 0 when every event was written.
    lost: u64,
}

struct Live {
    state: Mutex<LiveState>,
    tx: broadcast::Sender<LogRecord>,
    /// Set while a write of this log is in a guarded thread or waits for
    /// one, also after its caller gave it up (stage 5, C128(3)): no
    /// other write of the log is begun meanwhile, so that a write that
    /// the data directory answers late cannot land after a later one.
    held: Arc<AtomicBool>,
    progress: watch::Sender<Progress>,
    /// The open logs that this one is among, and under which id.
    home: std::sync::Weak<Lives>,
    id: DeploymentId,
}

type Lives = Mutex<HashMap<DeploymentId, Arc<Live>>>;

impl Live {
    fn new(home: &Arc<Lives>, id: DeploymentId, file: File, last_id: u64, lines: u64) -> Arc<Live> {
        let (tx, _) = broadcast::channel(1024);
        let (progress, _) = watch::channel(Progress {
            done: last_id,
            result: None,
            lost: 0,
        });
        Arc::new(Live {
            state: Mutex::new(LiveState {
                file: shared_files::Handle::new(file),
                next_id: last_id + 1,
                lines,
                tail: VecDeque::new(),
                asked: false,
                queue: VecDeque::new(),
                queued_bytes: 0,
                left_out: 0,
                writing: false,
                started: false,
                closed: false,
                takes: None,
            }),
            tx,
            held: Arc::new(AtomicBool::new(false)),
            progress,
            home: Arc::downgrade(home),
            id,
        })
    }

    fn state(&self) -> MutexGuard<'_, LiveState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forgets this writer if it was closed and has nothing left to
    /// write. Called with no lock held.
    fn forget_if_closed(self: &Arc<Live>) {
        {
            let state = self.state();
            if !state.closed || !state.queue.is_empty() || state.writing {
                return;
            }
        }
        if let Some(home) = self.home.upgrade() {
            let mut lives = home.lock().unwrap_or_else(|e| e.into_inner());
            if lives
                .get(&self.id)
                .is_some_and(|live| Arc::ptr_eq(live, self))
            {
                lives.remove(&self.id);
            }
        }
    }
}

/// The deployments that have a note in `dir`, in the order of their ids.
/// The listing is one guarded call. A directory that is not there has
/// none. A listing that fails or stands still finds none too, and is
/// logged, so that it is seen (L6 of the review of C135).
pub(crate) async fn noted_in(dir: PathBuf) -> Vec<DeploymentId> {
    let listed = dir.clone();
    let mut found: Vec<DeploymentId> = match shared_files::call(move || {
        let entries = match std::fs::read_dir(&listed) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                name.to_str()?.strip_suffix(".owed")?.parse().ok()
            })
            .collect())
    })
    .await
    {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(
                "the notes of results the log did not take could not be listed in {}; none are \
                 read at this start: {e}",
                dir.display()
            );
            Vec::new()
        }
    };
    found.sort();
    found
}

/// The logs of all deployments.
pub struct DeployLogs {
    dir: PathBuf,
    /// Where the notes of results the log did not take are kept: in the
    /// node's runtime directory, which is the node's own and not the
    /// directory of the logs, so that a note can be written where the log
    /// could not (stage 5, C135(1)).
    notes: PathBuf,
    live: Arc<Lives>,
    /// The deployments whose end this process tried to write and whose
    /// log did not take the result (stage 5, C122(2)).
    unended: Mutex<HashSet<DeploymentId>>,
    /// The deployments whose log's end is answered as not read. For
    /// tests ([`DeployLogs::fail_reads_of_end`]).
    unread: Mutex<HashSet<DeploymentId>>,
    /// The deployments whose log file is removed just before its next
    /// lock, and how many locks were taken on each log. For tests
    /// ([`DeployLogs::remove_before_lock`]).
    probe: Mutex<(HashSet<DeploymentId>, HashMap<DeploymentId, usize>)>,
}

impl DeployLogs {
    pub fn new(layout: &Layout) -> Self {
        Self {
            dir: layout.deployment_logs(),
            notes: layout.run_dir().join("owed-results"),
            live: Arc::new(Mutex::new(HashMap::new())),
            unended: Mutex::new(HashSet::new()),
            unread: Mutex::new(HashSet::new()),
            probe: Mutex::new((HashSet::new(), HashMap::new())),
        }
    }

    /// Removes the log of a deployment just before the next lock on it
    /// is asked for: the file that goes away between a look at it and the
    /// lock. For tests.
    #[doc(hidden)]
    pub fn remove_before_lock(&self, deployment: DeploymentId) {
        self.probe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .insert(deployment);
    }

    /// How many locks on the end of a deployment's log were taken. For
    /// tests.
    #[doc(hidden)]
    pub fn locks_taken(&self, deployment: DeploymentId) -> usize {
        let probe = self.probe.lock().unwrap_or_else(|e| e.into_inner());
        probe.1.get(&deployment).copied().unwrap_or(0)
    }

    /// Makes every read of the end of a deployment's log answer as a
    /// data directory that does not answer does, or stops that. For
    /// tests.
    #[doc(hidden)]
    pub fn fail_reads_of_end(&self, deployment: DeploymentId, fail: bool) {
        let mut unread = self.unread.lock().unwrap_or_else(|e| e.into_inner());
        if fail {
            unread.insert(deployment);
        } else {
            unread.remove(&deployment);
        }
    }

    /// How the log of a deployment ends (stage 5, C128(3)). Only the
    /// end of the file is read, in a guarded call that is awaited.
    pub(crate) async fn end(&self, deployment: DeploymentId) -> LogEnd {
        self.settle(deployment).await;
        if self
            .unread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&deployment)
        {
            return LogEnd::NotRead;
        }
        let path = self.path(deployment);
        shared_files::call(move || try_read_tail(&path, 1))
            .await
            .map_or(LogEnd::NotRead, |tail| end_from(&tail))
    }

    /// Whether the file of a deployment's log is in this node's log
    /// directory (stage 5, C125(2)). `None` when the data directory did
    /// not answer. Awaited, in a guarded call.
    pub(crate) async fn is_here(&self, deployment: DeploymentId) -> Option<bool> {
        let path = self.path(deployment);
        shared_files::call(move || Ok(path.is_file())).await.ok()
    }

    /// Notes that the end of a deployment was tried by this process and
    /// its log did not take the result.
    pub(crate) fn note_unended(&self, deployment: DeploymentId) {
        self.unended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(deployment);
    }

    /// Whether [`DeployLogs::note_unended`] named the deployment.
    pub(crate) fn unended(&self, deployment: DeploymentId) -> bool {
        self.unended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&deployment)
    }

    /// Makes `file` the open log of a deployment, in place of its file
    /// in the log directory. For tests: a file that takes no write
    /// stands for a full file system.
    #[doc(hidden)]
    pub fn open_on(&self, deployment: DeploymentId, file: File) {
        self.lives()
            .insert(deployment, Live::new(&self.live, deployment, file, 0, 0));
    }

    /// The file of a deployment's log.
    pub fn path(&self, deployment: DeploymentId) -> PathBuf {
        self.dir.join(format!("{deployment}.log"))
    }

    /// The note that the task's own end was stored and the log did not
    /// take the result (stage 5, C132(1), C135(1)). The next start of
    /// this node reads it and writes the result alone. It is in the
    /// node's runtime directory: a directory of the logs that is stuck or
    /// full takes no note either.
    fn owed_path(&self, deployment: DeploymentId) -> PathBuf {
        self.notes.join(format!("{deployment}.owed"))
    }

    /// Where the note of a deployment is. For tests.
    #[doc(hidden)]
    pub fn note_path(&self, deployment: DeploymentId) -> PathBuf {
        self.owed_path(deployment)
    }

    /// The directory of the notes.
    pub(crate) fn notes_dir(&self) -> PathBuf {
        self.notes.clone()
    }

    /// Writes the note of a result the log did not take. The new text is
    /// renamed into place. Whether the note is on the disk.
    #[doc(hidden)]
    pub async fn note_owed_result(&self, deployment: DeploymentId, result: &ResultEvent) -> bool {
        let path = self.owed_path(deployment);
        let Ok(text) = serde_json::to_vec(result) else {
            return false;
        };
        shared_files::call(move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // The text is on the disk before the name is: a cut must not
            // leave a note that is a part of one (C135(2)).
            let temporary = path.with_extension("tmp");
            let made = (|| {
                let mut file = std::fs::File::create(&temporary)?;
                std::io::Write::write_all(&mut file, &text)?;
                file.sync_all()?;
                drop(file);
                std::fs::rename(&temporary, &path)
            })();
            if made.is_err() {
                // A write that fails leaves no temporary file (C135(4)).
                let _ = std::fs::remove_file(&temporary);
            }
            made
        })
        .await
        .is_ok()
    }

    /// The place where an earlier version kept the note: beside the log.
    fn old_owed_path(&self, deployment: DeploymentId) -> PathBuf {
        self.dir.join(format!("{deployment}.owed"))
    }

    /// Where an earlier version kept the note of a deployment. For tests.
    #[doc(hidden)]
    pub fn old_note_path(&self, deployment: DeploymentId) -> PathBuf {
        self.old_owed_path(deployment)
    }

    /// The noted result, if the task left one. `Ok(None)` when there is
    /// no note. An error when the note is there and cannot be read.
    /// When there is none at its place, the place of the earlier version
    /// is read: one read of one known path, no listing (L2 of the review
    /// of C135). A file there that is not a note is logged and left; it
    /// is no note.
    pub(crate) async fn owed_result(
        &self,
        deployment: DeploymentId,
    ) -> std::io::Result<Option<ResultEvent>> {
        let path = self.owed_path(deployment);
        match shared_files::read(&path, 1024 * 1024).await {
            Ok(bytes) => {
                return serde_json::from_slice(&bytes).map(Some).map_err(|e| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let old = self.old_owed_path(deployment);
        match shared_files::read(&old, 1024 * 1024).await {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(result) => Ok(Some(result)),
                Err(e) => {
                    tracing::warn!(
                        deployment = %deployment,
                        "the old note of a result the log did not take is not a note and is \
                         left: {e}"
                    );
                    Ok(None)
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => {
                tracing::warn!(
                    deployment = %deployment,
                    "the old note of a result the log did not take could not be read and is \
                     left: {e}"
                );
                Ok(None)
            }
        }
    }

    /// Removes the note, and the one an earlier version may have left
    /// beside the log. A note that is already gone is nothing.
    pub(crate) async fn clear_owed_result(&self, deployment: DeploymentId) {
        for path in [self.owed_path(deployment), self.old_owed_path(deployment)] {
            match shared_files::remove_file(&path).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(
                    deployment = %deployment,
                    "the note of a result the log did not take could not be removed: {e}"
                ),
            }
        }
    }

    fn lives(&self) -> MutexGuard<'_, HashMap<DeploymentId, Arc<Live>>> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens the log of a deployment that is about to run. If the file
    /// exists, as after a Hub restart, new events follow those in it.
    ///
    /// Counting the events reads the whole file, so it is done on a thread
    /// for blocking work. A file that does not end with a line break, as
    /// after a crash in the middle of a write, gets one first, so that the
    /// next event is not joined to the partial line.
    pub async fn open(&self, deployment: DeploymentId) -> Result<DeployLog> {
        let open = self.lives().get(&deployment).cloned();
        if let Some(live) = open {
            if !live.state().closed {
                return Ok(DeployLog { live });
            }
            // Closed with events still to write: they are written
            // first, so that the ids of the file are read whole.
            self.settle(deployment).await;
            live.forget_if_closed();
            let mut lives = self.lives();
            if lives
                .get(&deployment)
                .is_some_and(|now| Arc::ptr_eq(now, &live))
            {
                lives.remove(&deployment);
            }
        }
        let dir = self.dir.clone();
        let path = self.path(deployment);
        // In a guarded thread (C74). Counting reads the whole file, so
        // it is long work, not one call.
        let (file, last_id, lines) =
            shared_files::long(move || Ok(reopen(&dir, &path)))
                .await
                .map_err(|e| io_error("cannot open the deployment log", &e))??;
        let live = Live::new(&self.live, deployment, file, last_id, lines);
        // Another caller may have opened it while the file was read: the
        // first one is kept.
        let live = Arc::clone(self.lives().entry(deployment).or_insert(live));
        Ok(DeployLog { live })
    }

    /// Takes the lock on the file of a deployment's log under which
    /// its end is read and written (stage 5, C130(3)): with a shared
    /// data directory a start of one node and the janitor of another
    /// may both find the end owed, and only one of them may read how
    /// the log ends and append to it at a time. The lock is `flock`'s
    /// on an open of the file made for it, so it also holds between two
    /// tasks of one process, and it goes when its holder dies.
    ///
    /// Another holder is waited for, for [`END_LOCK_WAIT`] at most; an
    /// error after that, and the caller writes nothing now. `None` when
    /// the log has no file at its place: nothing is there to share.
    #[doc(hidden)]
    pub async fn lock_end(&self, deployment: DeploymentId) -> Result<Option<EndLock>> {
        let path = self.path(deployment);
        let vanishes = self
            .probe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .remove(&deployment);
        if vanishes {
            let _ = shared_files::remove_file(&path).await;
        }
        // To append, not to read: on a file system of the network an
        // exclusive lock needs a file that is open for writing.
        let opened = shared_files::call(move || OpenOptions::new().append(true).open(&path)).await;
        let file = match opened {
            Ok(file) => shared_files::Handle::new(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error("cannot open the deployment log", &e)),
        };
        let waited = Instant::now();
        loop {
            let asked = file.clone();
            let held = shared_files::call(move || {
                match rustix::fs::flock(
                    asked.file(),
                    rustix::fs::FlockOperation::NonBlockingLockExclusive,
                ) {
                    Ok(()) => Ok(true),
                    Err(rustix::io::Errno::WOULDBLOCK) => Ok(false),
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|e| io_error("cannot lock the deployment log", &e))?;
            if held {
                *self
                    .probe
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .1
                    .entry(deployment)
                    .or_default() += 1;
                return Ok(Some(EndLock { file }));
            }
            if waited.elapsed() >= END_LOCK_WAIT {
                return Err(internal(
                    "another writer holds the deployment log to write its end",
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Forgets a finished deployment's writer. Its file stays. A writer
    /// that still has events to write, which after the awaited result
    /// it has not, is forgotten once they are written: nobody waits
    /// here.
    pub fn close(&self, deployment: DeploymentId) {
        let Some(live) = self.lives().get(&deployment).cloned() else {
            return;
        };
        live.state().closed = true;
        live.forget_if_closed();
    }

    /// The writer of a deployment whose log is open, and the id of the
    /// last event it was given.
    fn given(&self, deployment: DeploymentId) -> Option<(Arc<Live>, u64)> {
        let live = Arc::clone(self.lives().get(&deployment)?);
        let last = live.state().next_id - 1;
        Some((live, last))
    }

    /// Waits until what the deployment's writer was given so far is in
    /// the file, or was given up: a reader sees what was logged before
    /// it asked. Not for a task: it waits in the caller's thread.
    fn settle_blocking(&self, deployment: DeploymentId) {
        let Some((live, last)) = self.given(deployment) else {
            return;
        };
        let began = Instant::now();
        while live.progress.borrow().done < last && began.elapsed() < SETTLE_LIMIT {
            // Nobody writes: this thread does.
            drain_blocking(&live);
            if live.progress.borrow().done < last {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    /// [`DeployLogs::settle_blocking`] for a task: awaited.
    async fn settle(&self, deployment: DeploymentId) {
        let Some((live, last)) = self.given(deployment) else {
            return;
        };
        let mut progress = live.progress.subscribe();
        let _ = tokio::time::timeout(
            SETTLE_LIMIT,
            progress.wait_for(|progress| progress.done >= last),
        )
        .await;
    }

    /// The events with an id greater than `after` that exist now. All of
    /// them: for tests and short logs; the API reads in pages. Not for
    /// a task: it waits in the caller's thread.
    pub fn read(&self, deployment: DeploymentId, after: u64) -> Vec<LogRecord> {
        self.settle_blocking(deployment);
        let path = self.path(deployment);
        guarded(move || read_file(&path, after)).unwrap_or_default()
    }

    /// As [`DeployLogs::read`], up to the event at which the events read
    /// reach `max_bytes` as the file stores them. A reader that wants the
    /// rest asks again after the last id it got; an empty answer is the
    /// end of what exists now. Not for a task.
    pub fn read_bounded(
        &self,
        deployment: DeploymentId,
        after: u64,
        max_bytes: usize,
    ) -> Vec<LogRecord> {
        self.settle_blocking(deployment);
        let path = self.path(deployment);
        guarded(move || read_file_bounded(&path, after, max_bytes)).unwrap_or_default()
    }

    /// [`DeployLogs::read_bounded`] on a thread for blocking work, for a
    /// caller on the runtime's own threads. An error when that thread
    /// failed twice, rather than an empty page, which means the end.
    pub async fn read_page(
        &self,
        deployment: DeploymentId,
        after: u64,
        max_bytes: usize,
    ) -> Result<Vec<LogRecord>> {
        self.settle(deployment).await;
        read_page(self.path(deployment), after, max_bytes).await
    }

    /// At most the last `n` events, read from the end of the file, so that
    /// a long log is not read whole. Not for a task: it waits in the
    /// caller's thread; a task awaits [`DeployLogs::tail_of`].
    pub fn tail(&self, deployment: DeploymentId, n: usize) -> Vec<LogRecord> {
        self.settle_blocking(deployment);
        let path = self.path(deployment);
        guarded(move || read_tail(&path, n)).unwrap_or_default()
    }

    /// [`DeployLogs::tail`] for a task (stage 5, C128(4)): the guarded
    /// call is awaited, and no thread of the runtime waits for it.
    /// `None` when the data directory did not answer or the file could
    /// not be read: that is not a log without events.
    pub async fn tail_of(&self, deployment: DeploymentId, n: usize) -> Option<Vec<LogRecord>> {
        self.settle(deployment).await;
        let path = self.path(deployment);
        shared_files::call(move || try_read_tail(&path, n))
            .await
            .ok()
    }

    /// The error of a deployment that has ended, as its log records it:
    /// its last event, since nothing is written after the result. Only the
    /// end of the file is read. Not for a task; a task awaits
    /// [`DeployLogs::result_of`].
    pub fn result(&self, deployment: DeploymentId) -> Option<ResultEvent> {
        self.tail(deployment, 1)
            .into_iter()
            .find_map(|record| match record.event {
                DeploymentLogEvent::Result(result) => Some(result),
                _ => None,
            })
    }

    /// [`DeployLogs::result`] for a task: awaited.
    pub async fn result_of(&self, deployment: DeploymentId) -> Option<ResultEvent> {
        self.tail_of(deployment, 1)
            .await
            .unwrap_or_default()
            .into_iter()
            .find_map(|record| match record.event {
                DeploymentLogEvent::Result(result) => Some(result),
                _ => None,
            })
    }

    /// Whether the log of a deployment was read and does not end with
    /// its result (stage 5, C128(3)). `false` also when the data
    /// directory did not answer or the file could not be read: nobody
    /// writes an end on that, since the log may hold one. Awaited.
    pub async fn lacks_result(&self, deployment: DeploymentId) -> bool {
        matches!(self.end(deployment).await, LogEnd::Open | LogEnd::Begun)
    }

    /// The events with an id greater than `after`, then, while the
    /// deployment runs, each new event as it is written. The stream ends
    /// after the `result` event, or at the end of what exists when the
    /// deployment is not running in this process. Nothing is read here:
    /// the follower reads the file a page at a time as it is asked.
    pub fn follow(&self, deployment: DeploymentId, after: u64) -> LogFollower {
        // Subscribe first, so that nothing written while the file is read
        // is missed; what arrives twice is told apart by its id.
        let rx = self
            .lives()
            .get(&deployment)
            .map(|live| live.tx.subscribe());
        LogFollower {
            path: self.path(deployment),
            last: after,
            backlog: VecDeque::new(),
            rx,
            from_file: true,
            pending: None,
            done: false,
            #[cfg(test)]
            most_held: 0,
            #[cfg(test)]
            broken: false,
        }
    }

    /// Removes a deployment's log file.
    pub fn remove(&self, deployment: DeploymentId) {
        let path = self.path(deployment);
        let _ = shared_files::call_blocking(move || std::fs::remove_file(path));
    }
}

/// How long a writer of a deployment's end waits for another one that
/// holds the log's lock ([`DeployLogs::lock_end`]).
const END_LOCK_WAIT: Duration = Duration::from_secs(5);

/// The lock of [`DeployLogs::lock_end`], held until it is released or
/// dropped.
#[doc(hidden)]
pub struct EndLock {
    /// Closed by a guarded thread when the lock is dropped, which also
    /// gives the lock up.
    file: shared_files::Handle,
}

impl EndLock {
    /// Gives the lock up now, and not only when a guarded thread has
    /// closed the file.
    pub async fn release(self) {
        let file = self.file.clone();
        let _ = shared_files::call(move || {
            rustix::fs::flock(file.file(), rustix::fs::FlockOperation::Unlock)
                .map_err(std::io::Error::from)
        })
        .await;
    }
}

/// The most bytes of lines that wait to be written to one log. A line
/// that comes while more wait is left out, and the log says how many
/// were.
const QUEUE_BYTES: usize = 8 * 1024 * 1024;

/// The most bytes one write of a log holds.
const WRITE_BYTES: usize = 1024 * 1024;

/// How long a reader waits for what was logged before it asked.
const SETTLE_LIMIT: Duration = Duration::from_secs(10);

/// How long the result waits for a write of its log that was given up
/// and has not returned, where the pool has no limit of its own.
const RESULT_WAIT: Duration = Duration::from_secs(5);

/// One guarded call of code that is not a task (C74): `read` is a
/// bounded read of a log. `None` when the data directory does not
/// answer within the limit of one call.
fn guarded<T, F>(read: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    shared_files::call_blocking(move || Ok(read())).ok()
}

fn read_file(path: &Path, after: u64) -> Vec<LogRecord> {
    read_file_bounded(path, after, usize::MAX)
}

/// Opens a log's file to append, made if it is not there: the file, its
/// last id and how many `line` events it has. Blocking work.
fn reopen(dir: &Path, path: &Path) -> Result<(File, u64, u64)> {
    std::fs::create_dir_all(dir)
        .map_err(|e| io_error("cannot create the deployment log directory", &e))?;
    let (last_id, lines) = count_file(path);
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .map_err(|e| io_error("cannot open the deployment log", &e))?;
    end_with_newline(&mut file).map_err(|e| io_error("cannot write to the deployment log", &e))?;
    Ok((file, last_id, lines))
}

/// Writes a line break at the end of a file that has bytes and does not
/// end with one.
fn end_with_newline(file: &mut File) -> std::io::Result<()> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    let mut last = [0u8; 1];
    file.seek(SeekFrom::Start(len - 1))?;
    file.read_exact(&mut last)?;
    if last[0] != b'\n' {
        // The file is opened to append: this goes to its end.
        file.write_all(b"\n")?;
    }
    Ok(())
}

async fn read_page(path: PathBuf, after: u64, max_bytes: usize) -> Result<Vec<LogRecord>> {
    read_page_with(move || read_file_bounded(&path, after, max_bytes)).await
}

/// Runs a read of a page in a guarded thread (C74), and once more if
/// it was not answered. A failure is logged and is an error, never an
/// empty page, which would read as the end of the log.
async fn read_page_with<F>(read: F) -> Result<Vec<LogRecord>>
where
    F: Fn() -> Vec<LogRecord> + Clone + Send + 'static,
{
    let mut failure = None;
    for _ in 0..2 {
        let once = read.clone();
        // A read that panics is a read that failed, not the caller's
        // panic.
        let read = shared_files::call(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(once))
                .map_err(|_| std::io::Error::other("the read broke off"))
        });
        match read.await {
            Ok(page) => return Ok(page),
            Err(e) => {
                tracing::warn!("a read of a page of a deployment log failed: {e}");
                failure = Some(e);
            }
        }
    }
    Err(internal(format!(
        "the deployment log could not be read: {}",
        failure.map_or_else(String::new, |e| e.to_string())
    )))
}

/// The id of a stored line, read from its start without decoding the
/// rest: a line is written as `{"id":<n>,...`. `None` for a line that is
/// not one, or not whole.
fn line_id(line: &[u8]) -> Option<u64> {
    let rest = line.strip_prefix(b"{\"id\":")?;
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 19 || rest.get(digits) != Some(&b',') {
        return None;
    }
    std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()
}

/// The first line at or after byte `at` that has an id: where it starts,
/// and its id. Only that part of the file is read.
fn line_from(reader: &mut BufReader<File>, at: u64, line: &mut Vec<u8>) -> Option<(u64, u64)> {
    // A position just after a line break is the start of a line.
    let mut start = at;
    if at > 0 {
        reader.seek(SeekFrom::Start(at - 1)).ok()?;
        line.clear();
        let n = reader.read_until(b'\n', line).ok()?;
        start = at - 1 + n as u64;
    } else {
        reader.seek(SeekFrom::Start(0)).ok()?;
    }
    loop {
        line.clear();
        let n = reader.read_until(b'\n', line).ok()?;
        if n == 0 || line.last() != Some(&b'\n') {
            return None;
        }
        if let Some(id) = line_id(line) {
            return Some((start, id));
        }
        start += n as u64;
    }
}

/// Where the first line with an id greater than `after` starts. The ids
/// rise through the file, so this is a binary search over its bytes that
/// reads one line at each step.
fn start_after(reader: &mut BufReader<File>, len: u64, after: u64) -> u64 {
    if after == 0 {
        return 0;
    }
    let mut line = Vec::new();
    let (mut lo, mut hi) = (0u64, len);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match line_from(reader, mid, &mut line) {
            Some((start, id)) if id <= after => lo = start + 1,
            _ => hi = mid,
        }
    }
    lo
}

fn read_file_bounded(path: &Path, after: u64, max_bytes: usize) -> Vec<LogRecord> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return Vec::new();
    };
    let mut reader = BufReader::new(file);
    let start = start_after(&mut reader, len, after);
    let mut line = Vec::new();
    // The search ends at the start of a line or just after one: the rest
    // of that one is passed over.
    if reader
        .seek(SeekFrom::Start(start.saturating_sub(1)))
        .is_err()
    {
        return Vec::new();
    }
    if start > 0 && reader.read_until(b'\n', &mut line).is_err() {
        return Vec::new();
    }
    let mut read = 0usize;
    let mut records = Vec::new();
    while read < max_bytes {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // A line still being written is read when it is whole.
        if line.last() != Some(&b'\n') {
            break;
        }
        if line_id(&line).is_none_or(|id| id <= after) {
            continue;
        }
        let Some(record) = std::str::from_utf8(&line)
            .ok()
            .and_then(|l| decode(l.trim_end()))
        else {
            continue;
        };
        read = read.saturating_add(line.len());
        records.push(record);
    }
    records
}

/// The last id in the file and how many `line` events it has, read
/// through once without keeping them.
fn count_file(path: &Path) -> (u64, u64) {
    #[derive(Deserialize)]
    struct Head {
        id: u64,
        event: String,
    }
    let Ok(file) = File::open(path) else {
        return (0, 0);
    };
    let (mut last, mut lines) = (0, 0);
    for line in BufReader::new(file)
        .split(b'\n')
        .map_while(|line| line.ok())
    {
        if let Ok(head) = serde_json::from_slice::<Head>(&line) {
            last = head.id;
            if head.event == DeploymentLogEvent::LINE {
                lines += 1;
            }
        }
    }
    (last, lines)
}

/// The last `n` records of the file: it is read backwards a block at a
/// time until `n` whole lines are found, then forwards from there.
fn read_tail(path: &Path, n: usize) -> Vec<LogRecord> {
    const BLOCK: u64 = 64 * 1024;
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let mut start = len;
    let mut newlines = 0usize;
    let mut block = vec![0u8; BLOCK as usize];
    // The file ends with a newline; the one before the first line wanted
    // is number `n + 1` counted from the end.
    'search: while start > 0 {
        let from = start.saturating_sub(BLOCK);
        let size = usize::try_from(start - from).unwrap_or(0);
        if file.seek(SeekFrom::Start(from)).is_err() || file.read_exact(&mut block[..size]).is_err()
        {
            return Vec::new();
        }
        for (i, byte) in block[..size].iter().enumerate().rev() {
            if *byte == b'\n' {
                newlines += 1;
                if newlines > n {
                    start = from + i as u64 + 1;
                    break 'search;
                }
            }
        }
        start = from;
    }
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let records: Vec<LogRecord> = BufReader::new(file)
        .lines()
        .map_while(|line| line.ok())
        .filter_map(|line| decode(&line))
        .collect();
    let skip = records.len().saturating_sub(n);
    records.into_iter().skip(skip).collect()
}

/// Whether the last record of the log at `path` is its result. A log
/// that is not there, cannot be read, or ends otherwise has none.
/// Only the end of the file is read. Blocking work.
pub(crate) fn ends_with_result(path: &Path) -> bool {
    end_of(path) == LogEnd::Result
}

/// The line that the Hub writes into the log of a deployment before it
/// writes the end that what drove the deployment did not write (stage 5,
/// C122(1)). A log that ends with it names an end that was begun and
/// cut before its result: the event may be written already. It is
/// written by [`DeployLog::end_begun`], and nothing but the result is
/// written after it (C127(3)).
pub const END_BEGUN: &str =
    "what drove this deployment stopped before its end; the Hub writes the end now";

/// How a log ends. See [`end_of`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogEnd {
    /// The last record is the result.
    Result,
    /// The last record is the line [`END_BEGUN`].
    Begun,
    /// Anything else: also a log that is not there.
    Open,
    /// The end was not read (stage 5, C128(3)): the data directory did
    /// not answer, or the file is there and could not be read. The log
    /// may end with its result, so nothing is written on this answer.
    NotRead,
}

/// [`read_tail`], with an error where the file is there and cannot be
/// opened. A file that is not there has no events. Blocking work.
fn try_read_tail(path: &Path, n: usize) -> std::io::Result<Vec<LogRecord>> {
    match File::open(path) {
        Ok(_) => Ok(read_tail(path, n)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn end_from(tail: &[LogRecord]) -> LogEnd {
    match tail.last().map(|record| &record.event) {
        Some(DeploymentLogEvent::Result(_)) => LogEnd::Result,
        Some(DeploymentLogEvent::Line(line))
            if line.stream == LogStream::Hub && line.text == END_BEGUN =>
        {
            LogEnd::Begun
        }
        _ => LogEnd::Open,
    }
}

/// How the log at `path` ends. Only the end of the file is read.
/// Blocking work, not for a task.
pub(crate) fn end_of(path: &Path) -> LogEnd {
    let path = path.to_owned();
    match shared_files::call_blocking(move || try_read_tail(&path, 1)) {
        Ok(tail) => end_from(&tail),
        Err(_) => LogEnd::NotRead,
    }
}

/// The phase that the log at `path` says began last and did not
/// succeed: the phase a deployment was in when it was cut. A phase that
/// began and did not end is one; so is a phase that failed, which is
/// what the Hub writes before the line [`END_BEGUN`], so that an end
/// written again names the same phase (stage 5, C127(3)). With it,
/// whether the log says already that the phase failed: the writer of
/// the end does not say it a second time then (C130(5)). `None` where
/// the last phase succeeded, or none began. The whole file is read.
/// Blocking work.
pub(crate) fn phase_cut(path: &Path) -> Option<(Phase, bool)> {
    let path = path.to_owned();
    guarded(move || read_file(&path, 0))
        .unwrap_or_default()
        .into_iter()
        .rev()
        .find_map(|record| match record.event {
            DeploymentLogEvent::Phase(phase) => Some(phase),
            _ => None,
        })
        .filter(|phase| phase.status != PhaseStatus::Succeeded)
        .map(|phase| (phase.name, phase.status == PhaseStatus::Failed))
}

/// The writer of one deployment's log. Cheap to clone.
#[derive(Clone)]
pub struct DeployLog {
    live: Arc<Live>,
}

/// Clears the mark of a log's write when the write returns, or is
/// dropped without having run.
struct Held(Arc<AtomicBool>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// What one write of a log takes from its queue.
struct Batch {
    events: Vec<Queued>,
    file: shared_files::Handle,
    /// The batch is one event that is synced, the result or the line
    /// [`END_BEGUN`]: it waits for a write that was given up.
    sync: bool,
    /// For tests: the batch is one event that the file refuses.
    refused: bool,
}

/// Takes the next events to write, if nobody writes now. An event that
/// is synced is written alone, and so is one that the file refuses.
fn take_batch(live: &Live, begins: bool) -> Option<Batch> {
    let mut state = live.state();
    if begins {
        state.started = false;
    }
    if state.writing {
        return None;
    }
    let mut events = Vec::new();
    let mut bytes = 0;
    let mut sync = false;
    let mut refused = false;
    while let Some(next) = state.queue.front() {
        let alone = next.sync || next.refused;
        if !events.is_empty() && (alone || bytes + next.line.len() > WRITE_BYTES) {
            break;
        }
        let Some(next) = state.queue.pop_front() else {
            break;
        };
        bytes += next.line.len();
        state.queued_bytes = state.queued_bytes.saturating_sub(next.line.len());
        sync = next.sync;
        refused = next.refused;
        events.push(next);
        if alone {
            break;
        }
    }
    if events.is_empty() {
        return None;
    }
    state.writing = true;
    Some(Batch {
        events,
        file: state.file.clone(),
        sync,
        refused,
    })
}

/// The guarded work of one write: the lines, and for an event that is
/// synced the sync. It carries the log's mark, which is cleared when the work
/// returns, however late.
fn write_work(live: &Live, batch: &Batch) -> impl FnOnce() -> std::io::Result<()> + Send + 'static {
    live.held.store(true, Ordering::SeqCst);
    let held = Held(Arc::clone(&live.held));
    let file = batch.file.clone();
    let sync = batch.sync;
    let mut bytes = Vec::new();
    for event in &batch.events {
        bytes.extend_from_slice(&event.line);
    }
    move || {
        let _held = held;
        let mut file = file.file();
        file.write_all(&bytes)?;
        if sync {
            file.sync_all()?;
        }
        Ok(())
    }
}

/// Sends the events of a write and says how far the log has come. In
/// the order of the ids: under the log's lock.
fn end_batch(live: &Live, batch: Batch, written: bool) {
    let mut state = live.state();
    state.writing = false;
    let mut done = live.progress.borrow().done;
    let mut result = None;
    let mut lost = 0;
    for event in batch.events {
        done = done.max(event.record.id);
        if !written {
            lost = lost.max(event.record.id);
        }
        if matches!(event.record.event, DeploymentLogEvent::Result(_)) {
            result = Some(written);
        }
        let _ = live.tx.send(event.record);
    }
    live.progress.send_modify(|progress| {
        progress.done = done;
        progress.lost = progress.lost.max(lost);
        if result.is_some() {
            progress.result = result;
        }
    });
}

/// How long the result waits for a write that was given up.
fn result_wait() -> Duration {
    openseat_types::shared::pool()
        .limit()
        .unwrap_or(RESULT_WAIT)
}

/// Writes what the queue of a log holds, a write at a time, until it is
/// empty: the task of a log (stage 5, C128(4)). Each write is one
/// guarded call that is awaited, so no thread of the runtime waits on
/// the data directory, and the log's lock is not held meanwhile.
///
/// A write that the directory does not answer is given up after the
/// limit of one call. While it has not returned, nothing else is
/// written to the file (C128(3)): the events go to the followers only.
/// The result waits for it, at most the limit of one call more, and so
/// does the line [`END_BEGUN`]; one that still cannot be begun is not
/// written, and the next start writes the end.
async fn drain(live: Arc<Live>) {
    let mut begins = true;
    while let Some(batch) = take_batch(&live, begins) {
        begins = false;
        if batch.sync {
            let began = Instant::now();
            while live.held.load(Ordering::SeqCst) && began.elapsed() < result_wait() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let written = !batch.refused
            && !live.held.load(Ordering::SeqCst)
            && shared_files::call(write_work(&live, &batch)).await.is_ok();
        end_batch(&live, batch, written);
    }
    live.forget_if_closed();
}

/// [`drain`] in the caller's thread, for code that is not a task.
fn drain_blocking(live: &Arc<Live>) {
    while let Some(batch) = take_batch(live, false) {
        if batch.sync {
            let began = Instant::now();
            while live.held.load(Ordering::SeqCst) && began.elapsed() < result_wait() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let written = !batch.refused
            && !live.held.load(Ordering::SeqCst)
            && shared_files::call_blocking(write_work(live, &batch)).is_ok();
        end_batch(live, batch, written);
    }
    live.forget_if_closed();
}

impl DeployLog {
    fn state(&self) -> MutexGuard<'_, LiveState> {
        self.live.state()
    }

    /// Gives the event its id and puts it in the queue; `sync` says
    /// that it is written alone and the file synced after it. The
    /// caller calls [`DeployLog::pump`] once the log's lock is released.
    fn write(&self, state: &mut LiveState, event: DeploymentLogEvent, sync: bool) {
        let frame = event.to_frame();
        let stored = Stored {
            id: state.next_id,
            event: frame.event,
            data: serde_json::from_str(&frame.data).unwrap_or(serde_json::Value::Null),
        };
        let refused = match &mut state.takes {
            Some(0) => true,
            Some(left) => {
                *left -= 1;
                false
            }
            None => false,
        };
        // A log that cannot be written must not stop the deployment.
        let mut line = serde_json::to_vec(&stored).unwrap_or_default();
        if !line.is_empty() {
            line.push(b'\n');
        }
        let record = LogRecord {
            id: state.next_id,
            event,
        };
        state.next_id += 1;
        state.queued_bytes += line.len();
        state.queue.push_back(Queued {
            record,
            line,
            sync,
            refused,
        });
    }

    /// Sees that what the queue holds is written: by the log's task,
    /// started here if none runs, or, where no runtime is, in this
    /// thread. Never with the log's lock held.
    fn pump(&self) {
        {
            let mut state = self.state();
            if state.queue.is_empty() || state.writing || state.started {
                return;
            }
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                state.started = true;
                runtime.spawn(drain(Arc::clone(&self.live)));
                return;
            }
        }
        drain_blocking(&self.live);
    }

    /// A phase began, succeeded or failed.
    pub fn phase(&self, name: Phase, status: PhaseStatus, duration_ms: Option<u64>) {
        {
            let mut state = self.state();
            if state.asked {
                return;
            }
            self.write(
                &mut state,
                DeploymentLogEvent::Phase(PhaseEvent {
                    name,
                    status,
                    duration_ms,
                }),
                false,
            );
        }
        self.pump();
    }

    /// One line of output. A line break ends the line; a long line is cut.
    /// The line is written by the log's task: the caller does not wait
    /// for the file.
    pub fn line(&self, stream: LogStream, text: &str) {
        self.lines_of(stream, text);
        self.pump();
    }

    fn lines_of(&self, stream: LogStream, text: &str) {
        let mut state = self.state();
        if state.asked {
            return;
        }
        let text = text.strip_suffix('\n').unwrap_or(text);
        for text in text.split('\n') {
            let text = text.trim_end_matches('\r');
            let mut end = text.len().min(MAX_LINE_BYTES);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let text = &text[..end];
            // Also of a line that is left out below: the end of a failed
            // build's output says why it failed.
            if stream != LogStream::Hub {
                if state.tail.len() == TAIL_LINES {
                    state.tail.pop_front();
                }
                state.tail.push_back(text.to_owned());
            }
            if state.lines >= MAX_LINES {
                if state.lines == MAX_LINES {
                    state.lines += 1;
                    self.write(
                        &mut state,
                        DeploymentLogEvent::Line(LineEvent {
                            stream: LogStream::Hub,
                            text: "the log is full; further lines are left out".to_owned(),
                        }),
                        false,
                    );
                }
                return;
            }
            if state.queued_bytes > QUEUE_BYTES {
                // The file takes the lines slower than they come: this
                // one is left out, rather than held in memory or waited
                // for.
                state.left_out += 1;
                continue;
            }
            if state.left_out > 0 {
                let left_out = std::mem::take(&mut state.left_out);
                self.write(
                    &mut state,
                    DeploymentLogEvent::Line(LineEvent {
                        stream: LogStream::Hub,
                        text: format!(
                            "{left_out} lines are left out here: the log could not be written \
                             as fast as they came"
                        ),
                    }),
                    false,
                );
            }
            state.lines += 1;
            self.write(
                &mut state,
                DeploymentLogEvent::Line(LineEvent {
                    stream,
                    text: text.to_owned(),
                }),
                false,
            );
        }
    }

    /// A line the Hub writes itself.
    pub fn hub(&self, text: &str) {
        self.line(LogStream::Hub, text);
    }

    /// The line [`END_BEGUN`]: the Hub begins to write the end that what
    /// drove the deployment did not write. Whether it is in the file now
    /// and the file was synced (stage 5, C127(3)): the event of the end
    /// is written only after it, so a mark that is not on the disk would
    /// let a later start write the event again without saying that it is
    /// late. It is written also into a log that is at its cap of lines,
    /// and it is not among the lines that a full queue leaves out.
    ///
    /// Awaited (C128(4)): the mark waits its turn behind the events
    /// given before it and is written and synced by the log's one
    /// writer, as the result is.
    pub async fn end_begun(&self) -> bool {
        let mut progress = self.live.progress.subscribe();
        let id = {
            let mut state = self.state();
            if state.asked {
                return false;
            }
            state.lines = state.lines.saturating_add(1);
            let id = state.next_id;
            self.write(
                &mut state,
                DeploymentLogEvent::Line(LineEvent {
                    stream: LogStream::Hub,
                    text: END_BEGUN.to_owned(),
                }),
                true,
            );
            id
        };
        self.pump();
        progress
            .wait_for(|progress| progress.done >= id)
            .await
            .is_ok_and(|progress| progress.lost < id)
    }

    /// For tests: the file takes `records` more records and refuses
    /// every write after them, as a file system that fills up.
    #[doc(hidden)]
    pub fn refuse_after(&self, records: u64) {
        self.state().takes = Some(records);
    }

    /// The latest lines of output that are not the Hub's own, and forgets
    /// them: each phase's error carries the output of that phase.
    pub fn take_tail(&self) -> Vec<String> {
        self.state().tail.drain(..).collect()
    }

    /// The last event. Nothing is written after it. Whether it is in
    /// the file now and the file was synced (stage 5, C122(2)): a result
    /// that could not be written is no result, and whoever asks the log
    /// later finds none. A second call writes nothing and answers what
    /// the first did.
    ///
    /// The result is always tried (C128(3)): it waits its turn behind
    /// the events given before it, and for a write of this log that was
    /// given up and has not returned, at most the limit of one call.
    /// Awaited: no thread of the runtime waits on the data directory.
    pub async fn result(&self, state: DeploymentState, error: Option<ErrorBody>) -> bool {
        let mut progress = self.live.progress.subscribe();
        {
            let mut live = self.state();
            if !live.asked {
                live.asked = true;
                self.write(
                    &mut live,
                    DeploymentLogEvent::Result(ResultEvent { state, error }),
                    true,
                );
            }
        }
        self.pump();
        progress
            .wait_for(|progress| progress.result.is_some())
            .await
            .ok()
            .and_then(|progress| progress.result)
            .unwrap_or(false)
    }
}

/// Reads a deployment's log from an id onwards. See [`DeployLogs::follow`].
///
/// What the file holds is read a page of [`FOLLOW_PAGE_BYTES`] at a time,
/// on a thread for blocking work, until a page is empty; then the events
/// sent as they are written follow. The follower subscribed before it read
/// the file, and an event is written to the file before it is sent, so
/// the two meet without a gap; what both give is told apart by its id. A
/// follower too slow for the channel, or one that sees an id it did not
/// expect, reads the file again from its last id. A read of the file
/// that fails is logged and ends the stream with an error.
pub struct LogFollower {
    path: PathBuf,
    last: u64,
    backlog: VecDeque<LogRecord>,
    rx: Option<broadcast::Receiver<LogRecord>>,
    /// Whether the file may hold events after `last` not yet read.
    from_file: bool,
    /// An event sent after a gap, kept until the file has filled the gap.
    pending: Option<LogRecord>,
    done: bool,
    /// The most events the backlog held at once.
    #[cfg(test)]
    most_held: usize,
    /// Whether every read of the file fails, as when its thread panics.
    #[cfg(test)]
    broken: bool,
}

impl LogFollower {
    fn deliver(&mut self, record: LogRecord) -> LogRecord {
        self.last = record.id;
        if matches!(record.event, DeploymentLogEvent::Result(_)) {
            self.done = true;
        }
        record
    }

    /// Reads the next page of the file after the last event.
    async fn read_page(&self) -> Result<Vec<LogRecord>> {
        let (path, after) = (self.path.clone(), self.last);
        #[cfg(test)]
        if self.broken {
            return read_page_with(|| panic!("a read that fails")).await;
        }
        read_page(path, after, FOLLOW_PAGE_BYTES).await
    }

    /// The next event, `None` when the stream has ended, or an error that
    /// ends it: the file could not be read.
    pub async fn next(&mut self) -> Option<Result<LogRecord>> {
        loop {
            if self.done {
                return None;
            }
            if let Some(record) = self.backlog.pop_front() {
                if record.id > self.last {
                    return Some(Ok(self.deliver(record)));
                }
                continue;
            }
            if self.from_file {
                let page = match self.read_page().await {
                    Ok(page) => page,
                    Err(e) => {
                        self.done = true;
                        return Some(Err(e));
                    }
                };
                if page.is_empty() {
                    self.from_file = false;
                    if let Some(record) = self.pending.take()
                        && record.id > self.last
                    {
                        return Some(Ok(self.deliver(record)));
                    }
                } else {
                    self.backlog = page.into();
                    #[cfg(test)]
                    {
                        self.most_held = self.most_held.max(self.backlog.len());
                    }
                }
                continue;
            }
            let rx = self.rx.as_mut()?;
            match rx.recv().await {
                Ok(record) if record.id == self.last + 1 => return Some(Ok(self.deliver(record))),
                // Events are missing before this one: the file has them.
                Ok(record) if record.id > self.last => {
                    self.pending = Some(record);
                    self.from_file = true;
                }
                Ok(_) => {}
                // This reader was too slow for the channel: the file has
                // what it missed.
                Err(broadcast::error::RecvError::Lagged(_)) => self.from_file = true,
                Err(broadcast::error::RecvError::Closed) => {
                    self.rx = None;
                    self.from_file = true;
                }
            }
        }
    }

    /// Every remaining event, for callers that do not stream.
    pub async fn collect(mut self) -> Result<Vec<LogRecord>> {
        let mut all = Vec::new();
        while let Some(record) = self.next().await {
            all.push(record?);
        }
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::error::{Error, ErrorCode};

    fn logs() -> (tempfile::TempDir, DeployLogs) {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let logs = DeployLogs::new(&layout);
        (dir, logs)
    }

    fn texts(records: &[LogRecord]) -> Vec<String> {
        records
            .iter()
            .filter_map(|r| match &r.event {
                DeploymentLogEvent::Line(line) => Some(line.text.clone()),
                _ => None,
            })
            .collect()
    }

    /// [R9] A space with jobs is told what its backend lacks for runs; a
    /// space without them is not. Mutation caught: the runs' column left
    /// out of the lines.
    #[test]
    fn a_space_with_jobs_is_told_of_the_runs_column() {
        let mut caps = Capabilities::uniform("b", &Established::Tested);
        for report in &mut caps.protections {
            if report.protection == Protection::FsIsolation {
                report.runs = Established::missing("not for runs here");
            }
        }
        assert!(backend_lines("b", &caps, false).is_empty());
        let lines = backend_lines("b", &caps, true);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("`fs_isolation`"), "{lines:?}");
        assert!(
            lines[0].contains("runs MISSING: not for runs here"),
            "{lines:?}"
        );
        assert_eq!(
            missing_or_partial_for(&caps, true),
            vec![Protection::FsIsolation]
        );
        assert!(missing_or_partial(&caps).is_empty());
    }

    #[tokio::test]
    async fn events_get_rising_ids_and_are_read_back_from_the_file() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        log.phase(Phase::Plan, PhaseStatus::Started, None);
        log.line(LogStream::Stdout, "first\nsecond\r\n");
        log.result(DeploymentState::Succeeded, None).await;
        let all = logs.read(id, 0);
        assert_eq!(
            all.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(texts(&all), vec!["first", "second"]);
        assert!(matches!(all[3].event, DeploymentLogEvent::Result(_)));
        assert_eq!(all[1].to_frame().id.as_deref(), Some("2"));
    }

    #[tokio::test]
    async fn a_client_resumes_after_the_last_id_it_saw() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        for n in 0..5 {
            log.hub(&format!("line {n}"));
        }
        let mut first = logs.follow(id, 0);
        let mut seen = 0;
        for _ in 0..3 {
            seen = first.next().await.unwrap().unwrap().id;
        }
        drop(first);
        log.hub("line 5");
        log.result(DeploymentState::Succeeded, None).await;
        let rest = logs.follow(id, seen).collect().await.unwrap();
        assert_eq!(texts(&rest), vec!["line 3", "line 4", "line 5"]);
        assert_eq!(rest.first().unwrap().id, seen + 1);
        assert!(matches!(
            rest.last().unwrap().event,
            DeploymentLogEvent::Result(_)
        ));
    }

    #[tokio::test]
    async fn a_follower_sees_events_written_after_it_began_and_ends_at_the_result() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        log.hub("before");
        let follower = logs.follow(id, 0);
        let reading = tokio::spawn(follower.collect());
        tokio::task::yield_now().await;
        log.line(LogStream::Stderr, "during");
        let error = ErrorBody::from(Error::new(ErrorCode::RestoreTimeout, "too slow"))
            .phase(Phase::Restore)
            .log_tail(log.take_tail());
        log.result(DeploymentState::Failed, Some(error)).await;
        log.hub("after the result is not written");
        let all = reading.await.unwrap().unwrap();
        assert_eq!(texts(&all), vec!["before", "during"]);
        let DeploymentLogEvent::Result(result) = &all.last().unwrap().event else {
            panic!("the stream ends with the result");
        };
        let error = result.error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::RestoreTimeout);
        assert_eq!(error.phase, Some(Phase::Restore));
        assert_eq!(error.log_tail, vec!["during"]);
        assert_eq!(logs.result(id).unwrap().state, DeploymentState::Failed);
    }

    #[tokio::test]
    async fn a_finished_log_is_followed_to_its_end_without_a_writer() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        log.hub("only");
        log.result(DeploymentState::Cancelled, None).await;
        logs.close(id);
        drop(log);
        let all = logs.follow(id, 0).collect().await.unwrap();
        assert_eq!(all.len(), 2);
        // A log that does not exist is an empty stream, not an error.
        assert!(
            logs.follow(DeploymentId::new(), 0)
                .collect()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn long_lines_are_cut_and_the_tail_keeps_the_latest_output() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        log.line(LogStream::Stdout, &"é".repeat(MAX_LINE_BYTES));
        for n in 0..30 {
            log.line(LogStream::Stdout, &format!("out {n}"));
        }
        log.hub("not part of the tail");
        let all = logs.read(id, 0);
        assert!(texts(&all)[0].len() <= MAX_LINE_BYTES);
        let tail = log.take_tail();
        assert_eq!(tail.len(), TAIL_LINES);
        assert_eq!(tail.last().unwrap(), "out 29");
        assert!(log.take_tail().is_empty());
    }

    #[tokio::test]
    async fn the_tail_is_the_end_of_what_a_whole_read_gives() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        assert!(logs.tail(id, 5).is_empty(), "no file, no records");
        let log = logs.open(id).await.unwrap();
        // Several blocks, with lines longer than a block's remainder.
        for n in 0..3000 {
            let long = if n % 7 == 0 {
                "x".repeat(5000)
            } else {
                String::new()
            };
            log.line(LogStream::Stdout, &format!("out {n} {long}"));
        }
        let all = logs.read(id, 0);
        for n in [0, 1, 7, 200, 2999, 3000, 5000] {
            let tail = logs.tail(id, n);
            assert_eq!(tail, all[all.len().saturating_sub(n)..], "{n}");
        }
    }

    #[tokio::test]
    async fn a_bounded_read_stops_near_its_bound_and_goes_on_after_its_last_id() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        for n in 0..1000 {
            log.hub(&format!("line {n} {}", "x".repeat(100)));
        }
        log.result(DeploymentState::Succeeded, None).await;
        let all = logs.read(id, 0);
        let mut got = Vec::new();
        let mut after = 0;
        loop {
            let page = logs.read_bounded(id, after, 10_000);
            let Some(last) = page.last() else { break };
            assert!(page.len() < 100, "{}", page.len());
            after = last.id;
            got.extend(page);
        }
        assert_eq!(got, all);
        assert!(logs.read_bounded(DeploymentId::new(), 0, 10).is_empty());
    }

    async fn long_log(logs: &DeployLogs, id: DeploymentId, n: usize) -> DeployLog {
        let log = logs.open(id).await.unwrap();
        for i in 0..n {
            log.line(LogStream::Stdout, &format!("line {i} {}", "y".repeat(200)));
            if i % 1000 == 999 {
                // The log's task writes while the source of the lines
                // waits, as a process's output does.
                logs.settle(id).await;
            }
        }
        log
    }

    fn assert_rising_from_one(records: &[LogRecord]) {
        for (n, record) in records.iter().enumerate() {
            assert_eq!(record.id, n as u64 + 1, "no event is lost or given twice");
        }
    }

    #[tokio::test]
    async fn the_ids_of_lines_are_read_without_decoding_them() {
        assert_eq!(line_id(br#"{"id":42,"event":"line"}"#), Some(42));
        for bad in [
            &b"{\"id\":42"[..],
            b"{\"id\":,",
            b"{\"id\": 4,",
            b"{\"event\":\"x\",\"id\":4,",
            b"{\"id\":99999999999999999999,",
            b"",
        ] {
            assert_eq!(line_id(bad), None, "{}", String::from_utf8_lossy(bad));
        }
    }

    #[tokio::test]
    async fn pages_of_a_long_log_find_their_start_without_decoding_what_is_before() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = long_log(&logs, id, 50_000).await;
        log.result(DeploymentState::Succeeded, None).await;
        let started = std::time::Instant::now();
        DECODED.with(|n| n.set(0));
        let mut got = Vec::new();
        let mut after = 0;
        let mut pages = 0u64;
        loop {
            let page = logs.read_bounded(id, after, 64 * 1024);
            let Some(last) = page.last() else { break };
            after = last.id;
            got.extend(page);
            pages += 1;
        }
        let decoded = DECODED.with(|n| n.get());
        assert_eq!(got.len(), 50_001);
        assert_rising_from_one(&got);
        assert!(pages > 100, "{pages}");
        // Each line is decoded once, and the search reads no line whole:
        // reading from the start each time would decode millions.
        assert!(
            decoded <= 50_001 + pages,
            "{decoded} lines decoded in {pages} pages"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
        // A read from the middle starts at the right event, and one past
        // the end is empty.
        let page = logs.read_bounded(id, 31_337, 1000);
        assert_eq!(page[0].id, 31_338);
        assert!(logs.read_bounded(id, 50_001, 1000).is_empty());
        assert!(logs.read_bounded(id, u64::MAX, 1000).is_empty());
    }

    #[tokio::test]
    async fn a_search_passes_over_lines_that_are_not_whole_or_not_records() {
        let (dir, logs) = logs();
        let id = DeploymentId::new();
        let log = long_log(&logs, id, 300).await;
        logs.settle(id).await;
        logs.close(id);
        drop(log);
        // Damage: a line that is not a record in the middle, and a line
        // still being written at the end.
        let path = logs.path(id);
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines.insert(150, "not a record");
        let mut damaged = lines.join("\n");
        damaged.push_str("\n{\"id\":301,\"event\":\"li");
        std::fs::write(&path, damaged).unwrap();
        let _keep = dir;
        for after in [0, 1, 148, 149, 150, 151, 299, 300] {
            let page = logs.read_bounded(id, after, usize::MAX);
            assert_eq!(page.len() as u64, 300 - after, "after {after}");
            if let Some(first) = page.first() {
                assert_eq!(first.id, after + 1);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_long_log_is_followed_a_page_at_a_time_into_the_live_events() {
        let (_dir, logs) = logs();
        let logs = Arc::new(logs);
        let id = DeploymentId::new();
        let log = long_log(&logs, id, 50_000).await;
        let mut follower = logs.follow(id, 0);
        assert!(
            follower.backlog.is_empty(),
            "nothing is read before it is asked"
        );
        // More is written while the follower reads, faster than it reads at
        // first, so that it also falls behind the channel.
        let writer = {
            let log = log.clone();
            let runtime = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                for i in 0..5000 {
                    log.hub(&format!("live {i}"));
                }
                runtime.block_on(log.result(DeploymentState::Succeeded, None));
            })
        };
        let mut got = Vec::new();
        while let Some(record) = follower.next().await {
            got.push(record.unwrap());
        }
        writer.await.unwrap();
        assert_eq!(got.len(), 55_001);
        assert_rising_from_one(&got);
        assert!(matches!(
            got.last().unwrap().event,
            DeploymentLogEvent::Result(_)
        ));
        // One page at a time: never the whole log.
        let most = follower.most_held;
        assert!(most > 0 && most < 10_000, "the backlog held {most} events");
    }

    #[tokio::test]
    async fn a_follower_after_a_gap_in_the_channel_reads_the_gap_from_the_file() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        log.hub("one");
        // Written and sent before the follower begins.
        logs.settle(id).await;
        let mut follower = logs.follow(id, 0);
        assert_eq!(follower.next().await.unwrap().unwrap().id, 1);
        // The file is read to its end; what follows comes by the channel.
        assert!(follower.backlog.is_empty());
        follower.from_file = false;
        log.hub("two");
        log.hub("three");
        // As if event 2 had not come through the channel.
        let rx = follower.rx.as_mut().unwrap();
        assert_eq!(rx.recv().await.unwrap().id, 2);
        assert_eq!(follower.next().await.unwrap().unwrap().id, 2);
        assert_eq!(follower.next().await.unwrap().unwrap().id, 3);
        log.result(DeploymentState::Succeeded, None).await;
        assert_eq!(follower.next().await.unwrap().unwrap().id, 4);
        assert!(follower.next().await.is_none());
    }

    #[tokio::test]
    async fn a_reopened_log_continues_its_ids() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        log.hub("one");
        logs.close(id);
        drop(log);
        let log = logs.open(id).await.unwrap();
        log.hub("two");
        assert_eq!(
            logs.read(id, 0).iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[tokio::test]
    async fn a_reopened_log_after_a_partial_line_starts_its_next_event_on_a_line_of_its_own() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        log.hub("one");
        logs.settle(id).await;
        logs.close(id);
        drop(log);
        // As after a crash in the middle of a write.
        let path = logs.path(id);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"id\":2,\"event\":\"li");
        std::fs::write(&path, &text).unwrap();
        let log = logs.open(id).await.unwrap();
        log.hub("two");
        log.result(DeploymentState::Succeeded, None).await;
        let all = logs.read(id, 0);
        assert_eq!(texts(&all), vec!["one", "two"]);
        assert_eq!(all.iter().map(|r| r.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.lines().any(|l| l == "{\"id\":2,\"event\":\"li"),
            "the partial line stays apart: {text}"
        );
        // A file that ends with a line break gets none more.
        logs.close(id);
        drop(log);
        let before = std::fs::read(&path).unwrap();
        let _log = logs.open(id).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn a_read_of_the_file_that_fails_ends_the_follower_with_an_error() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        log.hub("one");
        let mut follower = logs.follow(id, 0);
        follower.broken = true;
        let error = follower.next().await.unwrap().unwrap_err();
        assert!(error.message.contains("could not be read"), "{error:?}");
        assert!(follower.next().await.is_none(), "the stream has ended");
        // A read that works gives the events.
        assert_eq!(logs.read_page(id, 0, 1000).await.unwrap().len(), 1);
    }

    /// [C122(2)] Writing the result says whether it is in the file. A
    /// file that takes no write, as on a full file system, gives a
    /// result that is not written, and a second call answers the same.
    #[tokio::test]
    async fn a_result_that_the_file_does_not_take_is_reported() {
        let (_dir, logs) = logs();
        let whole = DeploymentId::new();
        let log = logs.open(whole).await.unwrap();
        assert!(log.result(DeploymentState::Succeeded, None).await);
        assert!(log.result(DeploymentState::Succeeded, None).await);
        assert_eq!(end_of(&logs.path(whole)), LogEnd::Result);

        let full = DeploymentId::new();
        let file = OpenOptions::new().append(true).open("/dev/full").unwrap();
        logs.open_on(full, file);
        let log = logs.open(full).await.unwrap();
        assert!(!log.result(DeploymentState::Succeeded, None).await);
        assert!(!log.result(DeploymentState::Succeeded, None).await);
        assert_eq!(end_of(&logs.path(full)), LogEnd::Open);
    }

    /// [C122(1)] A log that ends with the line that begins an end says
    /// so, and only then.
    #[tokio::test]
    async fn a_log_says_whether_an_end_was_begun() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        assert_eq!(end_of(&logs.path(id)), LogEnd::Open);
        assert!(log.end_begun().await);
        assert_eq!(logs.end(id).await, LogEnd::Begun);
        assert_eq!(end_of(&logs.path(id)), LogEnd::Begun);
        log.line(LogStream::Stdout, END_BEGUN);
        assert_eq!(logs.end(id).await, LogEnd::Open, "not the Hub's line");
        log.hub(END_BEGUN);
        log.hub("more");
        assert_eq!(logs.end(id).await, LogEnd::Open);
        assert_eq!(end_of(&logs.path(id)), LogEnd::Open);
        // [C128(3)] An end that was not read is neither: the log may
        // hold a result.
        logs.fail_reads_of_end(id, true);
        assert_eq!(logs.end(id).await, LogEnd::NotRead);
        assert!(!logs.lacks_result(id).await);
        logs.fail_reads_of_end(id, false);
        assert!(logs.lacks_result(id).await);
    }

    /// [C127(3)] The mark is written also into a log that is at its cap
    /// of lines, where every other line is left out; and writing it
    /// says whether it is in the file.
    #[tokio::test]
    async fn the_mark_of_an_end_is_written_into_a_full_log_and_says_whether_it_is_written() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        for _ in 0..MAX_LINES {
            log.line(LogStream::Stdout, "x");
        }
        log.hub("left out");
        log.hub("left out too");
        logs.settle(id).await;
        let before = count_file(&logs.path(id)).0;
        log.hub(END_BEGUN);
        logs.settle(id).await;
        assert_eq!(count_file(&logs.path(id)).0, before, "a line is left out");
        assert_eq!(end_of(&logs.path(id)), LogEnd::Open);
        assert!(log.end_begun().await);
        assert_eq!(end_of(&logs.path(id)), LogEnd::Begun);

        // A file that takes no write: the mark is not written.
        let full = DeploymentId::new();
        let file = OpenOptions::new().append(true).open("/dev/full").unwrap();
        logs.open_on(full, file);
        assert!(!logs.open(full).await.unwrap().end_begun().await);
        // A file that takes one more record, and then none.
        let filling = DeploymentId::new();
        let log = logs.open(filling).await.unwrap();
        log.refuse_after(1);
        assert!(log.end_begun().await);
        assert!(!log.result(DeploymentState::Failed, None).await);
        assert_eq!(end_of(&logs.path(filling)), LogEnd::Begun);
    }

    /// The error of a deployment has the last lines of the output also when
    /// the log was full before they came.
    #[tokio::test]
    async fn the_last_lines_are_known_when_the_log_is_full() {
        let (_dir, logs) = logs();
        let log = logs.open(DeploymentId::new()).await.unwrap();
        for _ in 0..=MAX_LINES {
            log.line(LogStream::Stdout, "x");
        }
        log.line(LogStream::Stderr, "error: the last line");
        assert_eq!(log.take_tail().last().unwrap(), "error: the last line");
    }

    /// [C127(3), C128(4)] The mark is not among the lines that a full
    /// queue leaves out: lines come faster than the file takes them,
    /// some are left out, and the mark that follows is written.
    #[tokio::test]
    async fn the_mark_of_an_end_is_written_when_the_queue_is_full() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        // Nothing is written meanwhile: this task does not yield.
        let long = "x".repeat(MAX_LINE_BYTES);
        let given = 2 * QUEUE_BYTES / MAX_LINE_BYTES;
        for _ in 0..given {
            log.line(LogStream::Stdout, &long);
        }
        assert!(log.end_begun().await);
        assert_eq!(end_of(&logs.path(id)), LogEnd::Begun);
        let written = count_file(&logs.path(id)).0;
        assert!(written < given as u64, "{written} of {given}");
    }

    /// [C127(3)] The phase that failed is written before the mark, and
    /// a log that ends so still names the phase that was cut.
    #[tokio::test]
    async fn a_phase_that_failed_before_the_mark_is_the_phase_that_was_cut() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).await.unwrap();
        log.phase(Phase::Plan, PhaseStatus::Started, None);
        log.phase(Phase::Plan, PhaseStatus::Succeeded, Some(1));
        logs.settle(id).await;
        assert_eq!(phase_cut(&logs.path(id)), None);
        log.phase(Phase::Restore, PhaseStatus::Started, None);
        logs.settle(id).await;
        assert_eq!(phase_cut(&logs.path(id)), Some((Phase::Restore, false)));
        log.phase(Phase::Restore, PhaseStatus::Failed, None);
        assert!(log.end_begun().await);
        // The log says already that it failed (C130(5)).
        assert_eq!(phase_cut(&logs.path(id)), Some((Phase::Restore, true)));
    }

    /// [C130(3)] The lock of a log's end is held by one at a time, also
    /// by two tasks of one process, and a log without a file has none.
    #[tokio::test]
    async fn the_lock_of_a_log_s_end_is_held_by_one_at_a_time() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        assert!(logs.lock_end(id).await.unwrap().is_none(), "no file yet");
        logs.open(id).await.unwrap().hub("a line");
        logs.settle(id).await;
        let first = logs.lock_end(id).await.unwrap().expect("the file is there");
        let began = Instant::now();
        assert!(logs.lock_end(id).await.is_err(), "the lock was held twice");
        assert!(began.elapsed() >= END_LOCK_WAIT);
        // A waiting writer gets it when the first gives it up.
        let (second, ()) = tokio::join!(logs.lock_end(id), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            first.release().await;
        });
        drop(second.unwrap().expect("the file is there"));
    }

    /// Keeps the level and the text of each event that it sees.
    struct Seen(Arc<Mutex<Vec<(tracing::Level, String)>>>);

    struct Text(String);

    impl tracing::field::Visit for Text {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl tracing::Subscriber for Seen {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut text = Text(String::new());
            event.record(&mut text);
            self.0
                .lock()
                .unwrap()
                .push((*event.metadata().level(), text.0));
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// L6: a listing that fails is logged; a directory that is not there is
    /// not, and neither finds a note.
    #[test]
    fn a_listing_of_notes_that_fails_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, b"x").unwrap();
        let missing = dir.path().join("not-there");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (failed, absent) = tracing::subscriber::with_default(Seen(seen.clone()), || {
            runtime.block_on(async {
                let failed = noted_in(file.clone()).await;
                let logged = seen.lock().unwrap().len();
                assert_eq!(logged, 1, "{:?}", seen.lock().unwrap());
                let absent = noted_in(missing.clone()).await;
                (failed, absent)
            })
        });
        assert!(failed.is_empty() && absent.is_empty());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "a missing directory is not logged: {seen:?}");
        assert_eq!(seen[0].0, tracing::Level::WARN);
        assert!(seen[0].1.contains("could not be listed"), "{seen:?}");
    }
}
