//! The reads `GET /admin/status` makes of the data directory and of what
//! sits behind it (stage 6, C89, C105).
//!
//! A hard NFS mount whose server does not answer makes every read of the
//! volume wait for as long as the mount does. `admin status` is what an
//! operator asks first at such a time, so it never waits on one: while the
//! gate of `hub.lock` is shut the reads of the volume are not made, and
//! while it is open each one is bounded ([`READ_LIMIT`]). A part of the
//! answer that was not read is named in `unknown`, and a warning says why.
//!
//! Nothing here holds a lock of the Hub while it waits. Each read runs on a
//! task of its own; one that is cut off is left to end there, and no other
//! of its kind begins meanwhile ([`Busy`]), so that asking again and again
//! does not pile tasks, threads or connections up on a mount that does not
//! answer.

use crate::hub_lock::HubLock;
use crate::state::App;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

/// How long one read may take before the answer goes on without it.
pub const READ_LIMIT: Duration = Duration::from_secs(2);

/// How long the reads of the database for one answer may take in all, each
/// of them within [`READ_LIMIT`] of the one before making progress.
pub const TOTAL_LIMIT: Duration = Duration::from_secs(10);

/// What a read looks at: each kind is skipped, bounded and left alone as
/// a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The database: a file of the data directory on SQLite.
    Database,
    /// The notes the backends keep of runs, builds and moves in the data
    /// directory.
    Notes,
    /// The files that hold the credentials a Kubernetes API is reached
    /// with.
    Credentials,
    /// The tools whose version is asked of them.
    Tools,
    /// What the backends can do for volumes: the file system of their
    /// directory, and openseat-helper.
    Volumes,
}

impl Role {
    const ALL: [Role; 5] = [
        Role::Database,
        Role::Notes,
        Role::Credentials,
        Role::Tools,
        Role::Volumes,
    ];

    fn index(self) -> usize {
        match self {
            Role::Database => 0,
            Role::Notes => 1,
            Role::Credentials => 2,
            Role::Tools => 3,
            Role::Volumes => 4,
        }
    }

    /// What the warnings call it: its role, never its path.
    pub fn text(self) -> &'static str {
        match self {
            Role::Database => "the database",
            Role::Notes => "the notes the backends keep on the data directory",
            Role::Credentials => "the credential files of the backends",
            Role::Tools => "the tools whose version is shown",
            Role::Volumes => "what the backends can do for volumes",
        }
    }
}

/// How many reads of each kind were cut off and have not ended yet. Kept
/// by the Hub. A read that ends in time never counts, so answers asked
/// together do not hold each other up, and a read that ends does not
/// clear what another's stuck read counts.
#[derive(Default)]
pub struct Busy([AtomicUsize; 5]);

/// How far a read is: running, cut off (and counted in [`Busy`]), or ended.
const RUNNING: u8 = 0;
const CUT: u8 = 1;
const ENDED: u8 = 2;

/// Ends a read: once its task has ended, a read that was cut off stops
/// counting.
struct Free {
    busy: Arc<Busy>,
    role: Role,
    state: Arc<AtomicU8>,
}

impl Drop for Free {
    fn drop(&mut self) {
        if self.state.swap(ENDED, Ordering::SeqCst) == CUT {
            self.busy.0[self.role.index()].fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Makes a read wait before it begins: a stand-in for a mount that is
/// slow, for the tests. Gives the delay for a kind of read (and, for the
/// reads of the database, for its part: `""` is the task as a whole), if any.
pub type Slow = Arc<dyn Fn(Role, &str) -> Option<Duration> + Send + Sync>;

/// The parts of an answer that a task fills as it reads, for [`Reads::staged`].
pub trait Staging: Send + Sync {
    /// The parts not answered yet, each with the time its read last made
    /// progress.
    fn waiting(&self) -> Vec<(&'static str, std::time::Instant)>;
}

/// One part of an answer, put by the task that reads it.
pub struct Slot<T> {
    part: &'static str,
    value: Mutex<Option<T>>,
    beat: Mutex<std::time::Instant>,
}

impl<T> Slot<T> {
    pub fn new(part: &'static str) -> Slot<T> {
        Slot {
            part,
            value: Mutex::new(None),
            beat: Mutex::new(std::time::Instant::now()),
        }
    }

    /// The read made progress.
    pub fn beat(&self) {
        *self.beat.lock().unwrap_or_else(|e| e.into_inner()) = std::time::Instant::now();
    }

    pub fn put(&self, value: T) {
        *self.value.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
    }

    pub fn take(&self) -> Option<T> {
        self.value.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn waiting(&self) -> Option<(&'static str, std::time::Instant)> {
        let answered = self
            .value
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        (!answered).then(|| {
            (
                self.part,
                *self.beat.lock().unwrap_or_else(|e| e.into_inner()),
            )
        })
    }
}

/// What an answer is made with: the lock whose gate decides what is read,
/// how long a read may take and, for the tests, which reads are slow.
#[derive(Clone)]
pub struct Probe {
    pub lock: Option<Arc<HubLock>>,
    pub limit: Duration,
    /// How long the reads of the database take in all.
    pub total: Duration,
    pub slow: Option<Slow>,
}

impl Probe {
    /// What the Hub answers with: its own lock, the usual limit, no
    /// slowness.
    pub fn of(app: &App) -> Probe {
        Probe {
            lock: app.hub_lock.clone(),
            limit: READ_LIMIT,
            total: TOTAL_LIMIT,
            slow: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    /// The gate was shut: the read was not made.
    Shut,
    /// The read did not answer within the limit.
    Slow,
    /// An earlier read of the kind, cut off, still waits.
    Waiting,
    /// The read ended without an answer: its task failed.
    Failed,
}

struct Loss {
    role: Role,
    why: Why,
    parts: Vec<&'static str>,
}

/// The reads of one answer.
pub struct Reads {
    shut: bool,
    limit: Duration,
    total: Duration,
    slow: Option<Slow>,
    busy: Arc<Busy>,
    /// Whether each kind of read is of the volume: only those are skipped
    /// while the gate is shut.
    on_volume: [bool; 5],
    lost: Mutex<Vec<Loss>>,
    /// How long the reads of each kind have taken so far for this answer:
    /// together they are held to [`TOTAL_LIMIT`] (`total`).
    spent: Mutex<[Duration; 5]>,
}

impl Reads {
    pub fn new(app: &App, probe: &Probe) -> Reads {
        let data = app.layout.data_dir();
        let under = |path: &std::path::Path| path.starts_with(data);
        let on_volume = {
            let mut on = [false; 5];
            // The database is on the volume when it is the SQLite file and
            // that file is under the data directory (`server.state_dir` may
            // put it elsewhere).
            on[Role::Database.index()] = app.store.kind()
                == openseat_store::any::DatabaseKind::Sqlite
                && under(&app.layout.database());
            // Only a kind that keeps its notes in files reads the data
            // directory for them; a `kubernetes` kind keeps them in the
            // database.
            on[Role::Notes.index()] = openseat_exec::kinds::keeps_notes_in_files(&app.config);
            on[Role::Credentials.index()] = under(&app.config.server.keys_dir);
            on[Role::Tools.index()] = under(&app.config.tools.uv);
            on[Role::Volumes.index()] = under(&app.config.volumes_dir());
            on
        };
        Reads {
            shut: probe
                .lock
                .as_ref()
                .is_some_and(|lock| lock.fence().check().is_err()),
            limit: probe.limit,
            total: probe.total,
            slow: probe.slow.clone(),
            busy: app.status_busy.clone(),
            on_volume,
            lost: Mutex::new(Vec::new()),
            spent: Mutex::new([Duration::ZERO; 5]),
        }
    }

    /// Reads of no Hub: nothing is on the volume, and no read is held back
    /// by an earlier one. For the unit tests of the code that uses them.
    #[cfg(test)]
    pub(crate) fn detached(probe: &Probe) -> Reads {
        Reads {
            shut: false,
            limit: probe.limit,
            total: probe.total,
            slow: probe.slow.clone(),
            busy: Arc::default(),
            on_volume: [false; 5],
            lost: Mutex::new(Vec::new()),
            spent: Mutex::new([Duration::ZERO; 5]),
        }
    }

    fn lose(&self, role: Role, why: Why, parts: &[&'static str]) {
        self.lost
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Loss {
                role,
                why,
                parts: parts.to_vec(),
            });
    }

    /// Whether the read of `role` is not made at all, and why.
    fn refused(&self, role: Role) -> Option<Why> {
        let lost = self.lost.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(earlier) = lost.iter().find(|loss| loss.role == role) {
            return Some(earlier.why);
        }
        drop(lost);
        if self.shut && self.on_volume[role.index()] {
            return Some(Why::Shut);
        }
        (self.busy.0[role.index()].load(Ordering::SeqCst) > 0).then_some(Why::Waiting)
    }

    /// A read of `role`, for the `parts` of the answer, on a task of its
    /// own: when it does not end within the limit it is left to end by
    /// itself (a read that is dropped half way strands what it holds, such
    /// as a connection of the database's pool), and no other read of the
    /// kind begins until it has. `None` when it was not made, did not
    /// answer or failed; the parts are then unknown.
    pub async fn run<T: Send + 'static>(
        &self,
        role: Role,
        parts: &[&'static str],
        read: impl Future<Output = T> + Send + 'static,
    ) -> Option<T> {
        self.run_keyed(role, "", parts, read).await
    }

    /// [`Reads::run`] for one of several reads of a kind in an answer, told
    /// apart by `key` for the stand-in of a slow mount (the second argument
    /// of [`Slow`]). The reads of a kind take [`TOTAL_LIMIT`] in all: when
    /// that is used up the rest are not made and are unknown (slow).
    pub async fn run_keyed<T: Send + 'static>(
        &self,
        role: Role,
        key: &str,
        parts: &[&'static str],
        read: impl Future<Output = T> + Send + 'static,
    ) -> Option<T> {
        if let Some(why) = self.refused(role) {
            self.lose(role, why, parts);
            return None;
        }
        let left = self
            .total
            .saturating_sub(self.spent.lock().unwrap_or_else(|e| e.into_inner())[role.index()]);
        if left.is_zero() {
            self.lose(role, Why::Slow, parts);
            return None;
        }
        let began = std::time::Instant::now();
        let slow = self.slow.clone();
        let key = key.to_owned();
        let state = Arc::new(AtomicU8::new(RUNNING));
        let ended = Free {
            busy: self.busy.clone(),
            role,
            state: state.clone(),
        };
        let mut task = tokio::spawn(async move {
            let _ended = ended;
            if let Some(slow) = slow {
                if let Some(delay) = slow(role, "") {
                    tokio::time::sleep(delay).await;
                }
                if !key.is_empty()
                    && let Some(delay) = slow(role, &key)
                {
                    tokio::time::sleep(delay).await;
                }
            }
            read.await
        });
        let outcome = tokio::time::timeout(self.limit.min(left), &mut task).await;
        self.spent.lock().unwrap_or_else(|e| e.into_inner())[role.index()] += began.elapsed();
        match outcome {
            Ok(Ok(value)) => Some(value),
            Ok(Err(_)) => {
                self.lose(role, Why::Failed, parts);
                None
            }
            Err(_) => {
                self.cut(role, &state);
                self.lose(role, Why::Slow, parts);
                None
            }
        }
    }

    /// The stand-in for a slow mount, for the reads inside a task.
    pub fn slow_hook(&self) -> Option<Slow> {
        self.slow.clone()
    }

    /// A read that is given up while its task goes on: it counts as busy
    /// until the task ends.
    fn cut(&self, role: Role, state: &AtomicU8) {
        if state
            .compare_exchange(RUNNING, CUT, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.busy.0[role.index()].fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Reads of `role` that answer a part each, on one task: `task` fills
    /// the slots of `staging` as each read ends. A part that has made no
    /// progress for the limit is given up (unknown), the others are waited
    /// for, and the whole is waited for at most the answer's total; what answered is
    /// shown. The task is left to end by itself, counted in [`Busy`] while
    /// it has not.
    pub async fn staged(
        &self,
        role: Role,
        staging: Arc<dyn Staging>,
        task: impl Future<Output = ()> + Send + 'static,
    ) {
        if let Some(why) = self.refused(role) {
            for (part, _) in staging.waiting() {
                self.lose(role, why, &[part]);
            }
            return;
        }
        let state = Arc::new(AtomicU8::new(RUNNING));
        let ended = Free {
            busy: self.busy.clone(),
            role,
            state: state.clone(),
        };
        let slow = self.slow.clone();
        let handle = tokio::spawn(async move {
            let _ended = ended;
            if let Some(delay) = slow.and_then(|slow| slow(role, "")) {
                tokio::time::sleep(delay).await;
            }
            task.await;
        });
        let mut handle = handle;
        let began = std::time::Instant::now();
        // Whether the task has ended.
        let mut ended = false;
        loop {
            if handle.is_finished() {
                ended = true;
                break;
            }
            let waiting = staging.waiting();
            if waiting.is_empty() {
                // All answered: the task is about to end.
                let _ = tokio::time::timeout(Duration::from_millis(200), &mut handle).await;
                break;
            }
            let live = waiting.iter().any(|(_, beat)| beat.elapsed() < self.limit);
            if !live || began.elapsed() >= self.total {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Whatever the task did not answer is unknown: failed when the task
        // has ended without it.
        for (part, _) in staging.waiting() {
            let why = if ended { Why::Failed } else { Why::Slow };
            self.lose(role, why, &[part]);
        }
        self.cut(role, &state);
    }

    fn reason_text(&self, role: Role, why: Why) -> String {
        match why {
            Why::Shut => format!(
                "the gate of hub.lock is shut, so {} is not read (the volume does not answer)",
                role.text()
            ),
            Why::Slow => format!(
                "{} did not answer within {} s",
                role.text(),
                self.limit.as_secs_f64()
            ),
            Why::Waiting => format!(
                "{} did not answer to an earlier look that still waits",
                role.text()
            ),
            Why::Failed => format!("reading {} failed", role.text()),
        }
    }

    /// Why the reads of `role` were not made or did not answer, in words
    /// that name its role and never a path; `None` when all were read.
    pub fn reason(&self, role: Role) -> Option<String> {
        let lost = self.lost.lock().unwrap_or_else(|e| e.into_inner());
        let first = lost.iter().find(|loss| loss.role == role)?;
        Some(self.reason_text(role, first.why))
    }

    /// The parts of the answer that were not read, in the order they were
    /// met, each once.
    pub fn unknown(&self) -> Vec<String> {
        let lost = self.lost.lock().unwrap_or_else(|e| e.into_inner());
        let mut parts: Vec<String> = Vec::new();
        for part in lost.iter().flat_map(|loss| loss.parts.iter()) {
            if !parts.iter().any(|seen| seen == part) {
                parts.push((*part).to_owned());
            }
        }
        parts
    }

    /// What the answer says of what it did not read: one warning for each
    /// kind of read, with the parts that are unknown for it.
    pub fn warnings(&self) -> Vec<String> {
        let lost = self.lost.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for role in Role::ALL {
            let mine: Vec<&Loss> = lost.iter().filter(|loss| loss.role == role).collect();
            let Some(first) = mine.first() else {
                continue;
            };
            let mut parts: Vec<&str> = Vec::new();
            for part in mine.iter().flat_map(|loss| loss.parts.iter()) {
                if !parts.contains(part) {
                    parts.push(part);
                }
            }
            let reason = self.reason_text(role, first.why);
            out.push(format!(
                "status: {reason}; shown as unknown: {}",
                parts.join(", ")
            ));
        }
        out
    }
}
