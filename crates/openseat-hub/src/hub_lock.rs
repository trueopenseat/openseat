//! `hub.lock`: the lock on the shared volume that keeps a second copy of
//! the Hub's state from acting (stage 6, piece 6.4-D; design §10.5, C89,
//! C94, C96, C97).
//!
//! A Hub with a `kubernetes` backend takes `hub.lock` at the root of its
//! data directory, which is the shared volume, before it opens anything
//! else of the installation, and holds it for its life
//! ([`HubLock::take`]). A Hub outside the cluster, and one inside on
//! SQLite (one replica), takes it **exclusive**; the members of a
//! PostgreSQL database inside the cluster (6.3) take it **shared**. A Hub
//! that cannot take it refuses to start and names it: two Hubs outside
//! the cluster, or one outside and one inside, cannot run at once on one
//! volume, and that is what makes a move between the modes safe (C94).
//!
//! The lock is a fence between **copies of the state** (C98): a host
//! started from a backup or a copied state directory while the first
//! still runs. It is not a fence between members of one database, which
//! the database fences. What is locked is chosen by [`Scope`] (6.4-J):
//!
//! * [`Scope::Installation`], `hub.lock`: a Hub on SQLite (exclusive,
//!   inside or outside) and the members of a PostgreSQL database inside
//!   the cluster (shared).
//! * [`Scope::Copy`], `hub.lock.copy-<id>`: the members of one
//!   PostgreSQL database **outside** the cluster, shared, where `<id>` is
//!   made of how the database is named ([`copy_id`]). Members that name
//!   it alike are one copy; a Hub that names another database, or a
//!   restored copy, is another and is refused while the first copy has a
//!   member.
//!
//! Every scope, once its own file is held, **probes the others** (the
//! installation's file and every `hub.lock.copy-*`) by a non-blocking
//! exclusive lock that it lets go at once; one that is held refuses the
//! start. Each side locks its own file before it probes, so of two Hubs
//! that start together at least one sees the other and refuses (both may:
//! then the operator starts one again). A Hub of the shared modes that
//! finds its file free is the first of its copy ([`HubLock::alone`]): it
//! then raises the epoch floor of the fence at the API (C96 (3)).
//!
//! An NFS 4 lock is leased: a host cut off from the server loses it after
//! the server's lease time, and another Hub may take it. So the lock is
//! **confirmed** every 5 s (a write of a few bytes and a sync on the
//! lock's own descriptor, which fails with `EIO` once the client has lost
//! the lock's state), and every action that changes the installation is
//! asked of the gate ([`openseat_types::fence::Fence`]) that the
//! confirmations keep open. A confirmation counts from its issue on
//! `CLOCK_BOOTTIME`. A confirmation that fails ends the Hub: the lock is
//! never taken back, by the Hub or silently by the client (which
//! `recover_lost_locks = 0` on the host keeps from doing so).

use openseat_types::fence::{BootClock, CONFIRM_EVERY, Fence};
use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// The lock's file, at the root of the data directory.
pub const LOCK_NAME: &str = "hub.lock";

/// How many bytes each confirmation writes at the start of the file.
const RECORD_BYTES: usize = 160;

/// How the lock is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// One Hub at a time: a Hub outside the cluster, or one inside on
    /// SQLite. Such a Hub stands down on `agent.epoch_lower` (C96 (2)).
    Exclusive,
    /// The members of one PostgreSQL database inside the cluster.
    Shared,
}

impl Mode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Mode::Exclusive => "exclusive",
            Mode::Shared => "shared",
        }
    }
}

/// What the lock fences (see the module's text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The installation's `hub.lock`.
    Installation,
    /// One copy of a PostgreSQL database's members outside the cluster:
    /// the copy's id ([`copy_id`]).
    Copy(String),
}

/// The start of the name of a copy's lock file.
pub const COPY_PREFIX: &str = "hub.lock.copy-";

impl Scope {
    /// The lock's file for the scope, under the data directory.
    pub fn file(&self, data_dir: &Path) -> PathBuf {
        match self {
            Scope::Installation => data_dir.join(LOCK_NAME),
            Scope::Copy(id) => data_dir.join(format!("{COPY_PREFIX}{id}")),
        }
    }

    /// The files of the other scopes that exist under `data_dir`: those a
    /// Hub of this scope must find free.
    pub fn rivals(&self, data_dir: &Path) -> Vec<PathBuf> {
        let own = self.file(data_dir);
        let mut found = Vec::new();
        if let Ok(entries) = std::fs::read_dir(data_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if (name == LOCK_NAME || name.starts_with(COPY_PREFIX))
                    && entry.path() != own
                    && entry.file_type().is_ok_and(|t| t.is_file())
                {
                    found.push(entry.path());
                }
            }
        }
        found.sort();
        found
    }
}

/// The id of a copy of the database's members: sixteen hexadecimal digits
/// of a hash of how the database is named (its kind, host, port, name and
/// schema). Members that name the database alike share a copy; a host
/// named by its address in one configuration and by its name in another
/// is two copies, which the lock refuses: the safe error (6.4-J).
pub fn copy_id(database: &openseat_types::config::DatabaseConfig) -> String {
    use sha2::{Digest, Sha256};
    let text = format!(
        "{}\0{}\0{}\0{}\0{}",
        database.kind.as_str(),
        database.host.as_deref().unwrap_or("").to_ascii_lowercase(),
        database.port,
        database.name,
        database.schema
    );
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The scope and mode of a Hub's lock (6.4-J): the members of a
/// PostgreSQL database outside the cluster share their copy's scope;
/// every other Hub takes the installation's, exclusive on SQLite and
/// shared among the members of a PostgreSQL database inside the cluster.
pub fn scope_for(
    outside: bool,
    database: &openseat_types::config::DatabaseConfig,
) -> (Scope, Mode) {
    let sqlite = database.kind == openseat_types::config::DatabaseKind::Sqlite;
    match (outside, sqlite) {
        (true, false) => (Scope::Copy(copy_id(database)), Mode::Shared),
        _ => (Scope::Installation, mode_for(outside, sqlite)),
    }
}

/// The lock's mode for a Hub of the installation's scope: exclusive on
/// SQLite, shared for the members of a PostgreSQL database inside the
/// cluster. (Outside the cluster on PostgreSQL the members share their
/// copy's scope: [`scope_for`].)
pub fn mode_for(_outside: bool, sqlite: bool) -> Mode {
    if sqlite {
        Mode::Exclusive
    } else {
        Mode::Shared
    }
}

/// One confirmation: in the Hub, a write and a sync on the lock's own
/// descriptor ([`OnFile`]); a test gives its own.
pub trait Confirm: Send + 'static {
    /// The `count`th confirmation.
    fn confirm(&mut self, count: u64) -> io::Result<()>;
}

/// What is called once the lock is found lost, with why. The Hub ends.
pub type OnLost = Box<dyn Fn(&str) + Send + Sync + 'static>;

/// A confirmation on the lock's own descriptor: a record of the holder
/// written at the start of the file, and a sync. Once the NFS client has
/// lost the lock's state, the write or the sync fails with `EIO`.
pub struct OnFile {
    file: Arc<File>,
    holder: String,
}

impl Confirm for OnFile {
    fn confirm(&mut self, count: u64) -> io::Result<()> {
        let mut record = format!("{} confirmation {count}", self.holder).into_bytes();
        record.resize(RECORD_BYTES - 1, b' ');
        record.push(b'\n');
        self.file.write_all_at(&record, 0)?;
        self.file.sync_all()
    }
}

/// Why a confirmation failed, in words: `EIO` is the lost lock.
fn failure_text(what: &Path, e: &io::Error) -> String {
    if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) {
        format!(
            "{} is lost: its confirmation failed with EIO, which is how the NFS client says \
             that the server no longer holds the lock for this host (its lease ran out). \
             Another Hub may hold it now",
            what.display()
        )
    } else {
        format!(
            "{} cannot be confirmed ({e}): this Hub cannot show that it still holds it",
            what.display()
        )
    }
}

/// The machine's clock since boot, suspended time included: the clock a
/// confirmation is timed on (C89).
pub fn boot_clock() -> BootClock {
    Arc::new(|| {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        Duration::new(
            u64::try_from(t.tv_sec).unwrap_or(0),
            u32::try_from(t.tv_nsec).unwrap_or(0),
        )
    })
}

/// The stop of the confirmations: set when the lock is let go.
#[derive(Default)]
struct Stop {
    stopped: Mutex<bool>,
    told: Condvar,
}

impl Stop {
    fn set(&self) {
        *self.stopped.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.told.notify_all();
    }

    /// Waits `wait` at most; whether the stop was set.
    fn wait(&self, wait: Duration) -> bool {
        let stopped = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        let (stopped, _) = self
            .told
            .wait_timeout_while(stopped, wait, |stopped| !*stopped)
            .unwrap_or_else(|e| e.into_inner());
        *stopped
    }
}

/// `hub.lock`, held. Let go when dropped.
pub struct HubLock {
    path: PathBuf,
    scope: Scope,
    mode: Mode,
    /// Whether no one held this scope's file when this Hub took it.
    alone: bool,
    fence: Fence,
    stop: Arc<Stop>,
    /// The lock's open file, unlocked when the lock is let go. `None`
    /// for a lock of the tests that has no file.
    file: Option<Arc<File>>,
}

impl std::fmt::Debug for HubLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubLock")
            .field("path", &self.path)
            .field("mode", &self.mode)
            .field("fence", &self.fence)
            .finish()
    }
}

impl HubLock {
    /// Takes the scope's lock under `data_dir` in `mode`, without waiting,
    /// confirms it once and keeps confirming it every 5 s in a thread of
    /// its own. `holder` is written in the file for whoever finds it held
    /// (the member's name and the process). A lock another process holds
    /// refuses: the answer names the file and what its holder wrote.
    pub fn take(
        data_dir: &Path,
        scope: &Scope,
        mode: Mode,
        holder: &str,
        on_lost: OnLost,
    ) -> Result<HubLock, String> {
        let path = scope.file(data_dir);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o640)
            .custom_flags(libc_nofollow())
            .open(&path)
            .map_err(|e| format!("{} cannot be opened: {e}", path.display()))?;
        let held = |e: rustix::io::Errno, file: &File| -> String {
            let mut found = vec![0u8; RECORD_BYTES];
            let read = file.read_at(&mut found, 0).unwrap_or(0);
            found.truncate(read);
            let found = String::from_utf8_lossy(&found).trim().to_owned();
            let _ = e;
            if found.is_empty() {
                String::new()
            } else {
                format!(" (it wrote: {found})")
            }
        };
        // The first of the copy finds its file free: asked with an
        // exclusive lock that a shared one replaces at once.
        let mut alone = true;
        let mut tries = 0;
        loop {
            let result = match mode {
                Mode::Exclusive => {
                    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
                }
                Mode::Shared => {
                    match rustix::fs::flock(
                        &file,
                        rustix::fs::FlockOperation::NonBlockingLockExclusive,
                    ) {
                        Ok(()) => {
                            alone = true;
                            rustix::fs::flock(
                                &file,
                                rustix::fs::FlockOperation::NonBlockingLockShared,
                            )
                        }
                        Err(e) if e == rustix::io::Errno::WOULDBLOCK => {
                            alone = false;
                            rustix::fs::flock(
                                &file,
                                rustix::fs::FlockOperation::NonBlockingLockShared,
                            )
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            match result {
                Ok(()) => break,
                // A rival's probe holds the file for an instant: a shared
                // start tries again a few times before it refuses.
                Err(e)
                    if e == rustix::io::Errno::WOULDBLOCK && mode == Mode::Shared && tries < 3 =>
                {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) if e == rustix::io::Errno::WOULDBLOCK => {
                    return Err(format!(
                        "{} is held by another Hub{}: this Hub takes it {} and does not start. A \
                         second Hub on the same volume, inside or outside the cluster, never runs \
                         beside the first (C89). Stop the other Hub first, and fence its host if \
                         it holds a copy of the state (C97)",
                        path.display(),
                        held(e, &file),
                        mode.as_str()
                    ));
                }
                Err(e) => return Err(format!("{} cannot be locked: {e}", path.display())),
            }
        }
        // This scope's file is held: now the other scopes' files must be
        // free (6.4-J). Each side locks before it probes, so of two Hubs
        // starting together one at least sees the other.
        for rival in scope.rivals(data_dir) {
            let Ok(probe) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc_nofollow())
                .open(&rival)
            else {
                continue;
            };
            match rustix::fs::flock(&probe, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {
                    let _ = rustix::fs::flock(&probe, rustix::fs::FlockOperation::Unlock);
                }
                Err(e) if e == rustix::io::Errno::WOULDBLOCK => {
                    let _ = rustix::fs::flock(&file, rustix::fs::FlockOperation::Unlock);
                    return Err(format!(
                        "{} is held by a Hub of another copy of the state{}: this Hub's scope is \
                         {} and does not start. Hubs that share a PostgreSQL database outside \
                         the cluster name it alike (host, port, name and schema) and share one \
                         file; a Hub on SQLite, a member inside the cluster and a Hub on a \
                         restored copy never run beside them (C89, C96, C97). Stop the other \
                         Hubs first, and fence their host if it holds a copy of the state",
                        rival.display(),
                        held(e, &probe),
                        path.display()
                    ));
                }
                Err(_) => {}
            }
        }
        let file = Arc::new(file);
        let confirm = OnFile {
            file: Arc::clone(&file),
            holder: format!("{holder}, {} lock", mode.as_str()),
        };
        let mut lock = HubLock::start(&path, mode, confirm, boot_clock(), CONFIRM_EVERY, on_lost)?;
        lock.file = Some(file);
        lock.alone = alone;
        lock.scope = scope.clone();
        Ok(lock)
    }

    /// Confirms with `confirm` once, then every `every` in a thread of its
    /// own, on `clock`: [`HubLock::take`] gives the file's, a test its
    /// own. A first confirmation that fails refuses.
    pub fn start(
        path: &Path,
        mode: Mode,
        mut confirm: impl Confirm,
        clock: BootClock,
        every: Duration,
        on_lost: OnLost,
    ) -> Result<HubLock, String> {
        let fence = Fence::new(&path.display().to_string(), Arc::clone(&clock));
        let issued = fence.now();
        confirm.confirm(0).map_err(|e| failure_text(path, &e))?;
        fence.confirmed(issued);
        let stop = Arc::new(Stop::default());
        let (gate, stopping, what) = (fence.clone(), Arc::clone(&stop), path.to_owned());
        std::thread::Builder::new()
            .name("openseat-hub-lock".to_owned())
            .spawn(move || confirm_until_lost(confirm, &gate, &stopping, &what, every, &on_lost))
            .map_err(|e| format!("the confirmations of {} cannot begin: {e}", path.display()))?;
        Ok(HubLock {
            path: path.to_owned(),
            scope: Scope::Installation,
            mode,
            alone: true,
            fence,
            stop,
            file: None,
        })
    }

    /// The gate the confirmations keep open.
    pub fn fence(&self) -> &Fence {
        &self.fence
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Whether this Hub is the first of its copy: no one held its scope's
    /// file when it took it (always, for an exclusive lock). Only such a
    /// Hub raises the epoch floor (6.4-J, C96 (3)).
    pub fn alone(&self) -> bool {
        self.alone
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The scope this lock is of.
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// What `admin status` says of the lock while its gate is shut; `None`
    /// while it is confirmed.
    pub fn warning(&self) -> Option<String> {
        self.fence
            .check()
            .err()
            .map(|shut| format!("PROBLEM: {shut}"))
    }
}

impl Drop for HubLock {
    fn drop(&mut self) {
        // The gate shuts first, for good: the unlock below lets another
        // Hub take the lock, and this one must not go on changing things
        // for the rest of its window (C89).
        self.fence.lose("the lock was released");
        self.stop.set();
        if let Some(file) = &self.file {
            let _ = rustix::fs::flock(&**file, rustix::fs::FlockOperation::Unlock);
        }
    }
}

/// `O_NOFOLLOW`: the lock's file is never a link.
fn libc_nofollow() -> i32 {
    i32::try_from(rustix::fs::OFlags::NOFOLLOW.bits()).unwrap_or(0)
}

/// The thread of the confirmations: one every `every` from the issue of
/// the one before, each counted from its own issue. The first that fails
/// shuts the gate for good and ends the confirmations; nothing takes the
/// lock again.
fn confirm_until_lost(
    mut confirm: impl Confirm,
    fence: &Fence,
    stop: &Stop,
    what: &Path,
    every: Duration,
    on_lost: &OnLost,
) {
    let mut last = fence.now();
    let mut count = 1u64;
    loop {
        let wait = (last + every).saturating_sub(fence.now());
        if stop.wait(wait) {
            return;
        }
        let issued = fence.now();
        match confirm.confirm(count) {
            Ok(()) => fence.confirmed(issued),
            Err(e) => {
                let why = failure_text(what, &e);
                fence.lose(&why);
                if !stop.wait(Duration::ZERO) {
                    on_lost(&why);
                }
                return;
            }
        }
        last = issued;
        count += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// A clock that moves only when told to, in milliseconds.
    fn clock() -> (BootClock, Arc<AtomicU64>) {
        let at = Arc::new(AtomicU64::new(1_000_000));
        let read = Arc::clone(&at);
        (
            Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst))),
            at,
        )
    }

    /// Confirmations a test answers one by one: each waits for the
    /// answer it is given.
    struct Scripted {
        asked: mpsc::Sender<u64>,
        answers: mpsc::Receiver<io::Result<()>>,
    }

    impl Confirm for Scripted {
        fn confirm(&mut self, count: u64) -> io::Result<()> {
            let _ = self.asked.send(count);
            self.answers
                .recv()
                .unwrap_or_else(|_| Err(io::Error::other("the test ended")))
        }
    }

    fn scripted() -> (Scripted, mpsc::Receiver<u64>, mpsc::Sender<io::Result<()>>) {
        let (asked, seen) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        (Scripted { asked, answers }, seen, answer)
    }

    fn eio() -> io::Error {
        io::Error::from_raw_os_error(rustix::io::Errno::IO.raw_os_error())
    }

    fn lost_into(seen: &Arc<Mutex<Vec<String>>>) -> OnLost {
        let seen = Arc::clone(seen);
        Box::new(move |why| seen.lock().unwrap().push(why.to_owned()))
    }

    const WAIT: Duration = Duration::from_secs(10);

    #[test]
    fn a_second_hub_on_the_same_volume_does_not_take_the_lock_in_either_mode() {
        let dir = tempfile::tempdir().unwrap();
        let none = || -> OnLost { Box::new(|_| {}) };
        let first = HubLock::take(
            dir.path(),
            &Scope::Installation,
            Mode::Exclusive,
            "member hub-a",
            none(),
        )
        .unwrap();
        assert!(first.fence().check().is_ok(), "confirmed at once");
        // Outside, or inside on SQLite: refused, and the holder named.
        for mode in [Mode::Exclusive, Mode::Shared] {
            let refused =
                HubLock::take(dir.path(), &Scope::Installation, mode, "b", none()).unwrap_err();
            assert!(
                refused.contains("hub.lock is held by another Hub"),
                "{refused}"
            );
            assert!(
                refused.contains("member hub-a, exclusive lock"),
                "{refused}"
            );
        }
        drop(first);
        // Members of one database inside share it, and keep out a Hub
        // that takes it exclusive.
        let one =
            HubLock::take(dir.path(), &Scope::Installation, Mode::Shared, "m1", none()).unwrap();
        let two =
            HubLock::take(dir.path(), &Scope::Installation, Mode::Shared, "m2", none()).unwrap();
        let refused = HubLock::take(
            dir.path(),
            &Scope::Installation,
            Mode::Exclusive,
            "x",
            none(),
        )
        .unwrap_err();
        assert!(refused.contains("held by another Hub"), "{refused}");
        drop((one, two));
        HubLock::take(
            dir.path(),
            &Scope::Installation,
            Mode::Exclusive,
            "x",
            none(),
        )
        .unwrap();
    }

    #[test]
    fn letting_the_lock_go_shuts_the_gate_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let lock = HubLock::take(
            dir.path(),
            &Scope::Installation,
            Mode::Exclusive,
            "member hub-a",
            Box::new(|_| {}),
        )
        .unwrap();
        let gate = lock.fence().clone();
        assert!(gate.check().is_ok());
        drop(lock);
        // Within the 20 s of the last confirmation, yet nothing begins.
        let shut = gate.check().unwrap_err();
        assert!(shut.0.contains("released"), "{shut}");
        assert_eq!(gate.lost().as_deref(), Some("the lock was released"));
    }

    #[test]
    fn the_lock_file_says_who_holds_it_and_each_confirmation_rewrites_it() {
        let dir = tempfile::tempdir().unwrap();
        let lock = HubLock::take(
            dir.path(),
            &Scope::Installation,
            Mode::Exclusive,
            "member hub-a",
            Box::new(|_| {}),
        )
        .unwrap();
        let text = std::fs::read_to_string(dir.path().join(LOCK_NAME)).unwrap();
        assert_eq!(text.len(), RECORD_BYTES);
        assert!(
            text.starts_with("member hub-a, exclusive lock confirmation 0"),
            "{text}"
        );
        assert_eq!(lock.mode(), Mode::Exclusive);
    }

    #[test]
    fn the_modes_follow_where_the_hub_runs_and_its_database() {
        assert_eq!(mode_for(true, true), Mode::Exclusive);
        assert_eq!(mode_for(true, false), Mode::Shared);
        assert_eq!(mode_for(false, true), Mode::Exclusive);
        assert_eq!(mode_for(false, false), Mode::Shared);
    }

    #[test]
    fn a_blocked_confirmation_shuts_the_gate_20_s_after_the_last_issued_success() {
        let (clock, at) = clock();
        let (confirm, asked, answer) = scripted();
        let lost = Arc::new(Mutex::new(Vec::new()));
        answer.send(Ok(())).unwrap();
        let lock = HubLock::start(
            Path::new("/volume/hub.lock"),
            Mode::Exclusive,
            confirm,
            clock,
            Duration::from_millis(10),
            lost_into(&lost),
        )
        .unwrap();
        assert_eq!(asked.recv_timeout(WAIT).unwrap(), 0);
        assert!(lock.fence().check().is_ok());
        // The next confirmation is issued and blocks, as on a hard mount
        // whose server does not answer.
        assert_eq!(asked.recv_timeout(WAIT).unwrap(), 1);
        at.fetch_add(19_000, Ordering::SeqCst);
        assert!(lock.fence().check().is_ok(), "19 s after the last success");
        at.fetch_add(1_000, Ordering::SeqCst);
        let shut = lock.fence().check().unwrap_err();
        assert!(shut.0.contains("last confirmed 20 s ago"), "{shut}");
        assert!(lock.warning().unwrap().starts_with("PROBLEM: "));
        // It completes much later: it was issued 20 s ago, so it opens
        // nothing; the next, issued now, does.
        answer.send(Ok(())).unwrap();
        assert_eq!(asked.recv_timeout(WAIT).unwrap(), 2);
        assert!(lock.fence().check().is_err());
        answer.send(Ok(())).unwrap();
        assert_eq!(asked.recv_timeout(WAIT).unwrap(), 3);
        assert!(lock.fence().check().is_ok());
        assert!(lost.lock().unwrap().is_empty());
        drop(lock);
        drop(answer);
    }

    #[test]
    fn eio_on_a_confirmation_loses_the_lock_for_good_and_ends_the_hub() {
        let (clock, _) = clock();
        let (confirm, asked, answer) = scripted();
        let lost = Arc::new(Mutex::new(Vec::new()));
        answer.send(Ok(())).unwrap();
        let lock = HubLock::start(
            Path::new("/volume/hub.lock"),
            Mode::Exclusive,
            confirm,
            clock,
            Duration::from_millis(10),
            lost_into(&lost),
        )
        .unwrap();
        assert_eq!(asked.recv_timeout(WAIT).unwrap(), 0);
        assert_eq!(asked.recv_timeout(WAIT).unwrap(), 1);
        answer.send(Err(eio())).unwrap();
        let deadline = std::time::Instant::now() + WAIT;
        while lost.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "not told");
            std::thread::sleep(Duration::from_millis(5));
        }
        let why = lost.lock().unwrap()[0].clone();
        assert!(why.contains("/volume/hub.lock is lost"), "{why}");
        assert!(why.contains("EIO"), "{why}");
        assert!(lock.fence().check().unwrap_err().0.contains("is lost"));
        // Never taken back: no confirmation is made after the loss, so
        // none can succeed and reopen the gate behind the Hub's back.
        let _ = answer.send(Ok(()));
        assert!(asked.recv_timeout(Duration::from_millis(200)).is_err());
        assert!(lock.fence().check().is_err());
        assert_eq!(lost.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_first_confirmation_that_fails_refuses_the_start() {
        let (clock, _) = clock();
        let (confirm, _asked, answer) = scripted();
        answer.send(Err(eio())).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let refused = HubLock::start(
            Path::new("/volume/hub.lock"),
            Mode::Exclusive,
            confirm,
            clock,
            Duration::from_millis(10),
            Box::new(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap_err();
        assert!(refused.contains("is lost"), "{refused}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    fn none() -> OnLost {
        Box::new(|_| {})
    }

    fn postgres(host: &str, name: &str) -> openseat_types::config::DatabaseConfig {
        openseat_types::config::DatabaseConfig {
            kind: openseat_types::config::DatabaseKind::Postgres,
            host: Some(host.to_owned()),
            name: name.to_owned(),
            ..Default::default()
        }
    }

    /// [6.4-J, C98] Hubs outside the cluster that name one PostgreSQL
    /// database alike share a lock, the first of them says it was alone
    /// and the rest say they were not.
    #[test]
    fn members_outside_that_name_a_database_alike_share_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let database = postgres("db.example.org", "openseat");
        let (scope, mode) = scope_for(true, &database);
        assert!(matches!(scope, Scope::Copy(_)));
        assert_eq!(mode, Mode::Shared);
        let one = HubLock::take(dir.path(), &scope, mode, "member a", none()).unwrap();
        let two = HubLock::take(dir.path(), &scope, mode, "member b", none()).unwrap();
        let three = HubLock::take(dir.path(), &scope, mode, "member c", none()).unwrap();
        assert!(one.alone(), "the first of its copy");
        assert!(!two.alone() && !three.alone(), "the others join");
        assert_eq!(one.scope(), &scope);
        assert!(
            one.path()
                .ends_with(format!("{COPY_PREFIX}{}", copy_id(&database)))
        );
        // A member that leaves and one that comes back while another is
        // there is not alone; the last one's successor is.
        drop(one);
        let back = HubLock::take(dir.path(), &scope, mode, "member a", none()).unwrap();
        assert!(!back.alone());
        drop((back, two, three));
        let fresh = HubLock::take(dir.path(), &scope, mode, "member a", none()).unwrap();
        assert!(fresh.alone());
    }

    /// [6.4-J, C98, C96] A Hub on another copy (the database named
    /// otherwise, or a restored copy of it) is refused while the first
    /// copy has a member, and refuses the first copy's members in turn.
    #[test]
    fn a_hub_on_another_copy_of_the_state_is_refused_while_a_member_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (a, mode) = scope_for(true, &postgres("db1.example.org", "openseat"));
        let (b, _) = scope_for(true, &postgres("db2.example.org", "openseat"));
        assert_ne!(a, b);
        let first = HubLock::take(dir.path(), &a, mode, "member a", none()).unwrap();
        let refused = HubLock::take(dir.path(), &b, mode, "member x", none()).unwrap_err();
        assert!(refused.contains("another copy of the state"), "{refused}");
        assert!(refused.contains("member a, shared lock"), "{refused}");
        // The refused Hub left nothing behind: its own file is free.
        drop(first);
        let second = HubLock::take(dir.path(), &b, mode, "member x", none()).unwrap();
        let refused = HubLock::take(dir.path(), &a, mode, "member a", none()).unwrap_err();
        assert!(refused.contains("another copy of the state"), "{refused}");
        drop(second);
        HubLock::take(dir.path(), &a, mode, "member a", none()).unwrap();
    }

    /// [6.4-J, C89, C104] `hub.lock` stays exclusive between a Hub on SQLite
    /// and any copy of the members: the installation's file and the
    /// copies' files keep each other out, in both orders, whether the one
    /// in the installation's scope is exclusive (SQLite) or shared (a
    /// member inside the cluster).
    #[test]
    fn the_installations_lock_and_a_copys_keep_each_other_out() {
        let dir = tempfile::tempdir().unwrap();
        let (copy, shared) = scope_for(true, &postgres("db.example.org", "openseat"));
        for mode in [Mode::Exclusive, Mode::Shared] {
            let installation =
                HubLock::take(dir.path(), &Scope::Installation, mode, "inst", none()).unwrap();
            let refused = HubLock::take(dir.path(), &copy, shared, "outside", none()).unwrap_err();
            assert!(
                refused.contains("hub.lock is held by a Hub of another copy"),
                "{refused}"
            );
            drop(installation);
            let member = HubLock::take(dir.path(), &copy, shared, "outside", none()).unwrap();
            let refused =
                HubLock::take(dir.path(), &Scope::Installation, mode, "inst", none()).unwrap_err();
            assert!(refused.contains("hub.lock.copy-"), "{refused}");
            assert!(refused.contains("outside, shared lock"), "{refused}");
            drop(member);
        }
        // The same on SQLite outside: exclusive, in the installation's
        // scope (6.4-D), and so refused beside the copy's members.
        let (scope, mode) = scope_for(true, &openseat_types::config::DatabaseConfig::default());
        assert_eq!(
            (scope.clone(), mode),
            (Scope::Installation, Mode::Exclusive)
        );
        let member = HubLock::take(dir.path(), &copy, shared, "outside", none()).unwrap();
        assert!(HubLock::take(dir.path(), &scope, mode, "sqlite", none()).is_err());
        drop(member);
        // An offline sweep (exclusive, installation) is refused too.
        let member = HubLock::take(dir.path(), &copy, shared, "outside", none()).unwrap();
        assert!(
            HubLock::take(
                dir.path(),
                &Scope::Installation,
                Mode::Exclusive,
                "sweep",
                none()
            )
            .is_err()
        );
        drop(member);
    }

    /// [6.4-J] The copy's id is made of how the database is named: the
    /// same names give the same id, any difference a different one, and
    /// the host's case does not matter.
    #[test]
    fn a_copys_id_follows_how_the_database_is_named() {
        let base = postgres("db.example.org", "openseat");
        assert_eq!(
            copy_id(&base),
            copy_id(&postgres("DB.example.org", "openseat"))
        );
        assert_eq!(copy_id(&base).len(), 16);
        assert_ne!(
            copy_id(&base),
            copy_id(&postgres("db.example.org", "other"))
        );
        assert_ne!(copy_id(&base), copy_id(&postgres("192.0.2.10", "openseat")));
        let mut port = base.clone();
        port.port = 6543;
        assert_ne!(copy_id(&base), copy_id(&port));
        let mut schema = base.clone();
        schema.schema = "other".to_owned();
        assert_ne!(copy_id(&base), copy_id(&schema));
    }

    /// [6.4-J] What a Hub takes follows where it runs and its database.
    #[test]
    fn the_scope_follows_where_the_hub_runs_and_its_database() {
        let sqlite = openseat_types::config::DatabaseConfig::default();
        let pg = postgres("db.example.org", "openseat");
        assert_eq!(
            scope_for(false, &sqlite),
            (Scope::Installation, Mode::Exclusive)
        );
        assert_eq!(
            scope_for(true, &sqlite),
            (Scope::Installation, Mode::Exclusive)
        );
        assert_eq!(scope_for(false, &pg), (Scope::Installation, Mode::Shared));
        assert_eq!(
            scope_for(true, &pg),
            (Scope::Copy(copy_id(&pg)), Mode::Shared)
        );
    }

    /// [6.4-J] Files that are not locks, a lock file that is not a file and
    /// the Hub's own file are not rivals.
    #[test]
    fn only_the_other_scopes_lock_files_are_rivals() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            LOCK_NAME,
            "hub.lock.copy-aaaa",
            "hub.lock.copy-bbbb",
            "hub.lock.old",
            "other",
        ] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        std::fs::create_dir(dir.path().join("hub.lock.copy-dir")).unwrap();
        let names = |scope: Scope| -> Vec<String> {
            scope
                .rivals(dir.path())
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            names(Scope::Installation),
            ["hub.lock.copy-aaaa", "hub.lock.copy-bbbb"]
        );
        assert_eq!(
            names(Scope::Copy("aaaa".to_owned())),
            ["hub.lock", "hub.lock.copy-bbbb"]
        );
    }
}
