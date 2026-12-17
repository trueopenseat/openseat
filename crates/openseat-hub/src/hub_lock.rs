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
//! the database fences. So that several members outside the cluster
//! (6.4-J) can later share it per copy, what is locked is chosen by
//! [`Scope`]: today one scope, the whole installation.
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

/// What the lock fences. 6.4-D has one scope: the installation's copy of
/// the state, whatever database holds it. Several members outside the
/// cluster (6.4-J) take one copy's scope shared and another copy's
/// exclusive; the scope is what that piece adds a name to (a database
/// copy's id), without a new file layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Installation,
}

impl Scope {
    /// The lock's file for the scope, under the data directory.
    pub fn file(&self, data_dir: &Path) -> PathBuf {
        match self {
            Scope::Installation => data_dir.join(LOCK_NAME),
        }
    }
}

/// The lock's mode for a Hub: exclusive outside the cluster and on
/// SQLite, shared for the members of a PostgreSQL database inside it.
pub fn mode_for(outside: bool, sqlite: bool) -> Mode {
    if outside || sqlite {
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
    mode: Mode,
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
        let operation = match mode {
            Mode::Exclusive => rustix::fs::FlockOperation::NonBlockingLockExclusive,
            Mode::Shared => rustix::fs::FlockOperation::NonBlockingLockShared,
        };
        if let Err(e) = rustix::fs::flock(&file, operation) {
            if e == rustix::io::Errno::WOULDBLOCK {
                let mut found = vec![0u8; RECORD_BYTES];
                let read = file.read_at(&mut found, 0).unwrap_or(0);
                found.truncate(read);
                let found = String::from_utf8_lossy(&found).trim().to_owned();
                return Err(format!(
                    "{} is held by another Hub{}: this Hub takes it {} and does not start. A \
                     second Hub on the same volume, inside or outside the cluster, never runs \
                     beside the first (C89). Stop the other Hub first, and fence its host if \
                     it holds a copy of the state (C97)",
                    path.display(),
                    if found.is_empty() {
                        String::new()
                    } else {
                        format!(" (it wrote: {found})")
                    },
                    mode.as_str()
                ));
            }
            return Err(format!("{} cannot be locked: {e}", path.display()));
        }
        let file = Arc::new(file);
        let confirm = OnFile {
            file: Arc::clone(&file),
            holder: format!("{holder}, {} lock", mode.as_str()),
        };
        let mut lock = HubLock::start(&path, mode, confirm, boot_clock(), CONFIRM_EVERY, on_lost)?;
        lock.file = Some(file);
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
            mode,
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

    pub fn path(&self) -> &Path {
        &self.path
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
        assert_eq!(mode_for(true, false), Mode::Exclusive);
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
}
