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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long one read may take before the answer goes on without it.
pub const READ_LIMIT: Duration = Duration::from_secs(2);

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
}

impl Role {
    const ALL: [Role; 4] = [Role::Database, Role::Notes, Role::Credentials, Role::Tools];

    fn index(self) -> usize {
        match self {
            Role::Database => 0,
            Role::Notes => 1,
            Role::Credentials => 2,
            Role::Tools => 3,
        }
    }

    /// What the warnings call it: its role, never its path.
    pub fn text(self) -> &'static str {
        match self {
            Role::Database => "the database",
            Role::Notes => "the notes the backends keep on the data directory",
            Role::Credentials => "the credential files of the backends",
            Role::Tools => "the tools whose version is shown",
        }
    }
}

/// Which kinds of read have one that was cut off and has not ended yet.
/// Kept by the Hub. A read that ends in time never sets it, so answers
/// asked together do not hold each other up.
#[derive(Default)]
pub struct Busy([AtomicBool; 4]);

/// Ends a read: frees its kind once the task of a read that was cut off
/// has ended.
struct Free {
    busy: Arc<Busy>,
    role: Role,
    done: Arc<AtomicBool>,
}

impl Drop for Free {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        self.busy.0[self.role.index()].store(false, Ordering::SeqCst);
    }
}

/// Makes a read wait before it begins: a stand-in for a mount that is
/// slow, for the tests. Gives the delay for a kind of read, if any.
pub type Slow = Arc<dyn Fn(Role) -> Option<Duration> + Send + Sync>;

/// What an answer is made with: the lock whose gate decides what is read,
/// how long a read may take and, for the tests, which reads are slow.
#[derive(Clone)]
pub struct Probe {
    pub lock: Option<Arc<HubLock>>,
    pub limit: Duration,
    pub slow: Option<Slow>,
}

impl Probe {
    /// What the Hub answers with: its own lock, the usual limit, no
    /// slowness.
    pub fn of(app: &App) -> Probe {
        Probe {
            lock: app.hub_lock.clone(),
            limit: READ_LIMIT,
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
    slow: Option<Slow>,
    busy: Arc<Busy>,
    /// Whether each kind of read is of the volume: only those are skipped
    /// while the gate is shut.
    on_volume: [bool; 4],
    lost: Mutex<Vec<Loss>>,
}

impl Reads {
    pub fn new(app: &App, probe: &Probe) -> Reads {
        let data = app.layout.data_dir();
        let under = |path: &std::path::Path| path.starts_with(data);
        let on_volume = {
            let mut on = [false; 4];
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
            on
        };
        Reads {
            shut: probe
                .lock
                .as_ref()
                .is_some_and(|lock| lock.fence().check().is_err()),
            limit: probe.limit,
            slow: probe.slow.clone(),
            busy: app.status_busy.clone(),
            on_volume,
            lost: Mutex::new(Vec::new()),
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
        self.busy.0[role.index()]
            .load(Ordering::SeqCst)
            .then_some(Why::Waiting)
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
        if let Some(why) = self.refused(role) {
            self.lose(role, why, parts);
            return None;
        }
        let slow = self.slow.clone();
        let done = Arc::new(AtomicBool::new(false));
        let ended = Free {
            busy: self.busy.clone(),
            role,
            done: done.clone(),
        };
        let mut task = tokio::spawn(async move {
            let _ended = ended;
            if let Some(delay) = slow.and_then(|slow| slow(role)) {
                tokio::time::sleep(delay).await;
            }
            read.await
        });
        match tokio::time::timeout(self.limit, &mut task).await {
            Ok(Ok(value)) => Some(value),
            Ok(Err(_)) => {
                self.lose(role, Why::Failed, parts);
                None
            }
            Err(_) => {
                // Cut off: the kind is busy until the task ends.
                let flag = &self.busy.0[role.index()];
                flag.store(true, Ordering::SeqCst);
                if done.load(Ordering::SeqCst) {
                    flag.store(false, Ordering::SeqCst);
                }
                self.lose(role, Why::Slow, parts);
                None
            }
        }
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
            let reason = match first.why {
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
            };
            out.push(format!(
                "status: {reason}; shown as unknown: {}",
                parts.join(", ")
            ));
        }
        out
    }
}
