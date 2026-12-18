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
//! the database fences. What is locked is chosen by [`Scope`] (6.4-J), in
//! files of fixed names (no directory is listed: an NFS client may show a
//! stale listing):
//!
//! * [`Scope::Installation`], `hub.lock`: a Hub on SQLite (exclusive,
//!   inside or outside) and the members of a PostgreSQL database inside
//!   the cluster (shared).
//! * [`Scope::Copy`], `hub.lock.outside`: the members of one PostgreSQL
//!   database **outside** the cluster, shared. `hub.lock.copy` records the
//!   id of the copy that runs ([`copy_id`]: how the database is named and
//!   its `system_identifier`, so that a restored database under the same
//!   name is another copy). A Hub of another copy is refused while a
//!   member of the recorded one holds the shared lock.
//!
//! **Admission.** Every Hub that takes a lock first takes `hub.lock.admit`
//! exclusive, a short-held file, and keeps it until it has settled its
//! epoch (see [`HubLock::release_admission`]). Under it, and only under it,
//! a Hub reads the record, probes the other scope's file with a
//! non-blocking exclusive lock that it lets go at once (any answer but
//! "free" or "no such file" refuses the start, the error named), decides
//! whether it is **alone** (its own file is free) or joins others, writes
//! the record when alone, and takes its own file in its mode. A lock is
//! never converted between modes. So two Hubs that start together are
//! served one after the other: only the first is alone, it computes its
//! epoch and raises the epoch floor of the fence at the API (C96 (3))
//! before the second computes its own, which is then at least the floor.
//!
//! **A Hub of release 6.4-D inside the cluster** takes no admission and
//! looks at no file of 6.4-J. Members outside keep it from their database
//! and their volume by two checks. On the same database, a Hub outside
//! records its use in `schema_migrations` with a serial no binary reaches,
//! so that every 6.4-D Hub refuses the database (C104 (4)). On another
//! database on the same volume, each confirmation of a member outside also
//! looks, under admission, at `hub.lock`: held, it is lost, and the Hub
//! ends (`InsideHub`).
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

/// The admission lock: held by a Hub while it takes its lock and settles
/// its epoch.
pub const ADMIT_NAME: &str = "hub.lock.admit";
/// The lock of the members outside the cluster of one copy.
pub const OUTSIDE_NAME: &str = "hub.lock.outside";
/// The record of the id of the copy whose members run outside.
pub const COPY_RECORD_NAME: &str = "hub.lock.copy";

/// How long a Hub waits for admission while another settles.
pub const ADMIT_WAIT: Duration = Duration::from_secs(120);

impl Scope {
    /// The lock's file for the scope, under the data directory.
    pub fn file(&self, data_dir: &Path) -> PathBuf {
        match self {
            Scope::Installation => data_dir.join(LOCK_NAME),
            Scope::Copy(_) => data_dir.join(OUTSIDE_NAME),
        }
    }

    /// The file of the other scope, which a Hub of this one must find free.
    pub fn rival(&self, data_dir: &Path) -> PathBuf {
        match self {
            Scope::Installation => data_dir.join(OUTSIDE_NAME),
            Scope::Copy(_) => data_dir.join(LOCK_NAME),
        }
    }
}

/// The id of a copy of the database's members: sixteen hexadecimal digits
/// of a hash of how the database is named (its kind, host, port, name and
/// schema) and of the server's `system_identifier`, which `initdb` makes.
/// A logical restore (`pg_dump`, `db copy`) into another cluster is another
/// copy. A physical one (`pg_basebackup`, point-in-time recovery, a volume
/// snapshot, a promoted standby) keeps the identifier and is taken for the
/// same copy: only `hub.lock` and fencing the host (C97) stop it.
/// Members that name the database alike share a copy; a host named by its
/// address in one configuration and by its name in another is two copies,
/// which the lock refuses: the safe error (6.4-J).
pub fn copy_id(
    database: &openseat_types::config::DatabaseConfig,
    system_identifier: &str,
) -> String {
    use sha2::{Digest, Sha256};
    let text = format!(
        "{}\0{}\0{}\0{}\0{}\0{}",
        database.kind.as_str(),
        database.host.as_deref().unwrap_or("").to_ascii_lowercase(),
        database.port,
        database.name,
        database.schema,
        system_identifier
    );
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The scope and mode of a Hub's lock (6.4-J): the members of a
/// PostgreSQL database outside the cluster share their copy's scope
/// (`system_identifier` is the server's, read before: [`scope_of`]);
/// every other Hub takes the installation's, exclusive on SQLite and
/// shared among the members of a PostgreSQL database inside the cluster.
pub fn scope_for(
    outside: bool,
    database: &openseat_types::config::DatabaseConfig,
    system_identifier: &str,
) -> (Scope, Mode) {
    let sqlite = database.kind == openseat_types::config::DatabaseKind::Sqlite;
    match (outside, sqlite) {
        (true, false) => (
            Scope::Copy(copy_id(database, system_identifier)),
            Mode::Shared,
        ),
        _ => (Scope::Installation, mode_for(outside, sqlite)),
    }
}

/// [`scope_for`] for a configuration: a Hub outside on PostgreSQL asks the
/// server for its `system_identifier` first (`pg_control_system()`), and
/// is refused with the grant it needs where its role may not.
pub async fn scope_of(config: &openseat_types::config::HubConfig) -> Result<(Scope, Mode), String> {
    let outside = config.kubernetes_outside();
    let sqlite = config.database.kind == openseat_types::config::DatabaseKind::Sqlite;
    let system = if outside && !sqlite {
        crate::database::system_identifier(config).await?
    } else {
        String::new()
    };
    Ok(scope_for(outside, &config.database, &system))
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

/// What a Hub of this scope wrote in a lock file, for the refusal that
/// names the holder.
fn holder_of(file: &File) -> String {
    let mut found = vec![0u8; RECORD_BYTES];
    let read = file.read_at(&mut found, 0).unwrap_or(0);
    found.truncate(read);
    let found = String::from_utf8_lossy(&found).trim().to_owned();
    if found.is_empty() {
        String::new()
    } else {
        format!(" (it wrote: {found})")
    }
}

/// `O_NOFOLLOW | O_CLOEXEC`: a lock's file is never a link and never
/// reaches a child process.
fn open_flags() -> i32 {
    i32::try_from((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC).bits()).unwrap_or(0)
}

/// Opens a lock's file for reading and writing (a lock on a descriptor
/// opened read-only may be refused by an NFS client), made if `create`.
fn open_lock(path: &Path, create: bool) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o640)
        .custom_flags(open_flags())
        .open(path)
}

/// What a probe of another scope's file found.
enum Probed {
    /// No such file: no Hub of that scope ever ran here.
    Absent,
    /// Nobody holds it.
    Free,
    /// Someone holds it: what it wrote.
    Held(String),
}

/// Tries `file` with an exclusive lock that is let go at once. Any answer
/// that is not "got it" or "held" is an error, never "free": a probe that
/// cannot be made proves nothing.
fn try_exclusive(file: &File, path: &Path) -> Result<bool, String> {
    match rustix::fs::flock(file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {
            rustix::fs::flock(file, rustix::fs::FlockOperation::Unlock).map_err(|e| {
                format!("{} was probed but cannot be unlocked: {e}", path.display())
            })?;
            Ok(true)
        }
        Err(e) if e == rustix::io::Errno::WOULDBLOCK => Ok(false),
        Err(e) => Err(format!(
            "{} cannot be probed for another Hub's lock ({e}): the Hub does not start, since a \
             probe that cannot be made proves nothing (C89, 6.4-J)",
            path.display()
        )),
    }
}

fn probe(path: &Path) -> Result<Probed, String> {
    let file = match open_lock(path, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Probed::Absent),
        Err(e) => {
            return Err(format!(
                "{} cannot be opened to look for another Hub's lock ({e}): the Hub does not \
                 start (C89, 6.4-J)",
                path.display()
            ));
        }
    };
    Ok(if try_exclusive(&file, path)? {
        Probed::Free
    } else {
        Probed::Held(holder_of(&file))
    })
}

/// The copy's record, read from a file opened afresh (so that the NFS
/// client revalidates it): `None` where there is none.
fn read_record(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim().to_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!(
            "{} cannot be read ({e}): the Hub does not start (6.4-J)",
            path.display()
        )),
    }
}

fn write_record(path: &Path, id: &str) -> Result<(), String> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o640)
        .custom_flags(open_flags())
        .open(path)
        .map_err(|e| format!("{} cannot be written: {e}", path.display()))?;
    file.write_all(id.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("{} cannot be written: {e}", path.display()))
}

/// The admission lock: exclusive on `hub.lock.admit`, taken by polling for
/// up to `wait`.
fn admit(data_dir: &Path, holder: &str, wait: Duration) -> Result<File, String> {
    let path = data_dir.join(ADMIT_NAME);
    let file =
        open_lock(&path, true).map_err(|e| format!("{} cannot be opened: {e}", path.display()))?;
    let end = std::time::Instant::now() + wait;
    loop {
        match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => break,
            Err(e) if e == rustix::io::Errno::WOULDBLOCK => {
                if std::time::Instant::now() >= end {
                    return Err(format!(
                        "{} is held by a Hub that is starting{}, and did not let go within {} s: \
                         this Hub does not start. A Hub that starts holds it until it has settled \
                         its epoch; if that Hub is stuck, stop it",
                        path.display(),
                        holder_of(&file),
                        wait.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("{} cannot be locked: {e}", path.display())),
        }
    }
    let mut text = format!("{holder}, starting").into_bytes();
    text.truncate(RECORD_BYTES);
    let _ = file.set_len(0);
    let _ = file.write_all_at(&text, 0);
    Ok(file)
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
    /// For a lock of a copy of the state: the data directory, whose
    /// `hub.lock` is looked at with every confirmation after the first.
    watch: Option<PathBuf>,
}

/// What a confirmation found of `hub.lock` held beside a copy's members.
#[derive(Debug)]
struct InsideHub(String);

impl std::fmt::Display for InsideHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InsideHub {}

/// Looks, under admission, at the installation lock beside a copy's
/// members: a Hub inside the cluster of another database on the same volume
/// holds it, and takes no admission and probes nothing (release 6.4-D), so
/// that only this look finds it. Under admission, so that two members'
/// looks never meet: each is an exclusive take. A start in progress holds
/// admission, and the look waits for the next confirmation.
fn watch_installation_lock(data_dir: &Path) -> io::Result<()> {
    let admit_path = data_dir.join(ADMIT_NAME);
    let admission = open_lock(&admit_path, true)?;
    match rustix::fs::flock(
        &admission,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    ) {
        Ok(()) => {}
        Err(e) if e == rustix::io::Errno::WOULDBLOCK => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    let found = probe(&data_dir.join(LOCK_NAME));
    let _ = rustix::fs::flock(&admission, rustix::fs::FlockOperation::Unlock);
    match found {
        Ok(Probed::Absent | Probed::Free) => Ok(()),
        Ok(Probed::Held(by)) => Err(io::Error::other(InsideHub(format!(
            "{} is held by a Hub that is not a member of this copy{by}: a Hub inside the \
             cluster of another database, or on SQLite, started on this volume while the \
             members outside ran. Members of a copy and such a Hub never run beside each \
             other (C89, C96). Stop the other Hub first, and fence its host if it holds a \
             copy of the state (C97)",
            data_dir.join(LOCK_NAME).display()
        )))),
        Err(e) => Err(io::Error::other(e)),
    }
}

impl Confirm for OnFile {
    fn confirm(&mut self, count: u64) -> io::Result<()> {
        if let (Some(dir), true) = (&self.watch, count > 0) {
            watch_installation_lock(dir)?;
        }
        let mut record = format!("{} confirmation {count}", self.holder).into_bytes();
        record.resize(RECORD_BYTES - 1, b' ');
        record.push(b'\n');
        self.file.write_all_at(&record, 0)?;
        self.file.sync_all()
    }
}

/// Why a confirmation failed, in words: `EIO` is the lost lock.
fn failure_text(what: &Path, e: &io::Error) -> String {
    if let Some(inside) = e.get_ref().and_then(|x| x.downcast_ref::<InsideHub>()) {
        return inside.0.clone();
    }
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
    /// Admission, while this Hub still holds it ([`HubLock::release_admission`]).
    admission: Mutex<Option<File>>,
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
    /// [`HubLock::take_admitted`], with admission let go at once: for a
    /// Hub that settles no epoch (an offline sweep, a test).
    pub fn take(
        data_dir: &Path,
        scope: &Scope,
        mode: Mode,
        holder: &str,
        on_lost: OnLost,
    ) -> Result<HubLock, String> {
        let lock = HubLock::take_admitted(data_dir, scope, mode, holder, on_lost)?;
        lock.release_admission();
        Ok(lock)
    }

    /// Takes the scope's lock under `data_dir` in `mode`, without waiting
    /// for it, confirms it once and keeps confirming it every 5 s in a
    /// thread of its own. `holder` is written in the file for whoever
    /// finds it held (the member's name and the process). A lock another
    /// process holds refuses: the answer names the file and what its
    /// holder wrote.
    ///
    /// It is all done **under admission** (see the module's text), which
    /// the returned lock still holds: the caller settles its epoch (the
    /// floor of the fence at the API is raised by a Hub that is
    /// [`alone`](HubLock::alone)) and then calls
    /// [`HubLock::release_admission`]. Until it does, no other Hub on the
    /// volume starts.
    pub fn take_admitted(
        data_dir: &Path,
        scope: &Scope,
        mode: Mode,
        holder: &str,
        on_lost: OnLost,
    ) -> Result<HubLock, String> {
        HubLock::take_waiting(data_dir, scope, mode, holder, on_lost, ADMIT_WAIT)
    }

    /// [`HubLock::take_admitted`], waiting up to `wait` for admission.
    pub fn take_waiting(
        data_dir: &Path,
        scope: &Scope,
        mode: Mode,
        holder: &str,
        on_lost: OnLost,
        wait: Duration,
    ) -> Result<HubLock, String> {
        let admission = admit(data_dir, holder, wait)?;
        let path = scope.file(data_dir);
        let file = open_lock(&path, true)
            .map_err(|e| format!("{} cannot be opened: {e}", path.display()))?;
        // Alone: no one holds this scope's file (asked with an exclusive
        // lock that is let go at once; under admission no one can take it
        // between this and the take below).
        let alone = try_exclusive(&file, &path)?;
        if mode == Mode::Exclusive && !alone {
            return Err(held_text(&path, &file, mode));
        }
        let record = data_dir.join(COPY_RECORD_NAME);
        if let Scope::Copy(id) = scope {
            let recorded = read_record(&record)?;
            if !alone && recorded.as_deref() != Some(id.as_str()) {
                return Err(format!(
                    "{} is held by members of another copy of the state{}: the copy recorded in \
                     {} is `{}`, this Hub's is `{id}` (how its database is named and its \
                     system identifier). Two copies of the state never run beside each other \
                     (C96, C97). Stop the other Hubs first, and fence their host if it holds a \
                     copy of the state",
                    path.display(),
                    holder_of(&file),
                    record.display(),
                    recorded.as_deref().unwrap_or("none readable")
                ));
            }
        }
        // The other scope's file must be free (or never made).
        if let Probed::Held(found) = probe(&scope.rival(data_dir))? {
            return Err(format!(
                "{} is held by a Hub of another copy of the state{found}: this Hub's scope is {} \
                 and does not start. Hubs that share a PostgreSQL database outside the cluster \
                 name it alike and share one file; a Hub on SQLite, a member inside the cluster \
                 and a Hub on a restored copy never run beside them (C89, C96, C97). Stop the \
                 other Hubs first, and fence their host if it holds a copy of the state",
                scope.rival(data_dir).display(),
                path.display()
            ));
        }
        if let (Scope::Copy(id), true) = (scope, alone) {
            write_record(&record, id)?;
        }
        // The take, a few times over: a Hub of release 6.4-D inside the
        // cluster probes nothing, but one that is leaving may hold the file
        // for an instant.
        let operation = match mode {
            Mode::Exclusive => rustix::fs::FlockOperation::NonBlockingLockExclusive,
            Mode::Shared => rustix::fs::FlockOperation::NonBlockingLockShared,
        };
        let mut tries = 0;
        loop {
            match rustix::fs::flock(&file, operation) {
                Ok(()) => break,
                Err(e) if e == rustix::io::Errno::WOULDBLOCK && tries < 3 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) if e == rustix::io::Errno::WOULDBLOCK => {
                    return Err(held_text(&path, &file, mode));
                }
                Err(e) => return Err(format!("{} cannot be locked: {e}", path.display())),
            }
        }
        let file = Arc::new(file);
        let confirm = OnFile {
            file: Arc::clone(&file),
            holder: format!("{holder}, {} lock", mode.as_str()),
            watch: matches!(scope, Scope::Copy(_)).then(|| data_dir.to_owned()),
        };
        let mut lock = HubLock::start(&path, mode, confirm, boot_clock(), CONFIRM_EVERY, on_lost)?;
        lock.file = Some(file);
        lock.alone = alone;
        lock.scope = scope.clone();
        *lock_of(&lock.admission) = Some(admission);
        Ok(lock)
    }

    /// Lets go of admission: the next Hub on the volume may start. A Hub
    /// calls it once its epoch is settled, or at once if it settles none;
    /// the lock's drop does it too.
    pub fn release_admission(&self) {
        if let Some(file) = lock_of(&self.admission).take() {
            let _ = rustix::fs::flock(&file, rustix::fs::FlockOperation::Unlock);
        }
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
            admission: Mutex::new(None),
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
        self.release_admission();
        if let Some(file) = &self.file {
            let _ = rustix::fs::flock(&**file, rustix::fs::FlockOperation::Unlock);
        }
    }
}

fn lock_of<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The refusal of a lock that another Hub holds.
fn held_text(path: &Path, file: &File, mode: Mode) -> String {
    format!(
        "{} is held by another Hub{}: this Hub takes it {} and does not start. A second Hub on \
         the same volume, inside or outside the cluster, never runs beside the first (C89). Stop \
         the other Hub first, and fence its host if it holds a copy of the state (C97)",
        path.display(),
        holder_of(file),
        mode.as_str()
    )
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

    const SYSTEM: &str = "7301234567890123456";

    fn copy(host: &str, system: &str) -> (Scope, Mode) {
        scope_for(true, &postgres(host, "openseat"), system)
    }

    /// [6.4-J, C98] Hubs outside the cluster that name one PostgreSQL
    /// database alike share a lock, the first of them says it was alone
    /// and the rest say they were not; the copy's id is recorded.
    #[test]
    fn members_outside_that_name_a_database_alike_share_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let database = postgres("db.example.org", "openseat");
        let (scope, mode) = scope_for(true, &database, SYSTEM);
        assert!(matches!(scope, Scope::Copy(_)));
        assert_eq!(mode, Mode::Shared);
        let one = HubLock::take(dir.path(), &scope, mode, "member a", none()).unwrap();
        let two = HubLock::take(dir.path(), &scope, mode, "member b", none()).unwrap();
        let three = HubLock::take(dir.path(), &scope, mode, "member c", none()).unwrap();
        assert!(one.alone(), "the first of its copy");
        assert!(!two.alone() && !three.alone(), "the others join");
        assert_eq!(one.scope(), &scope);
        assert!(one.path().ends_with(OUTSIDE_NAME));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(COPY_RECORD_NAME)).unwrap(),
            copy_id(&database, SYSTEM)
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
    /// otherwise, or a restored database under the same name, which has
    /// another system identifier) is refused while the first copy has a
    /// member, and refuses the first copy's members in turn. The record
    /// of a copy that has no member is stale and is overwritten.
    #[test]
    fn a_hub_on_another_copy_of_the_state_is_refused_while_a_member_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (a, mode) = copy("db1.example.org", SYSTEM);
        let (named, _) = copy("db2.example.org", SYSTEM);
        let (restored, _) = copy("db1.example.org", "7399999999999999999");
        assert_ne!(a, named);
        assert_ne!(a, restored);
        for other in [&named, &restored] {
            let first = HubLock::take(dir.path(), &a, mode, "member a", none()).unwrap();
            let refused = HubLock::take(dir.path(), other, mode, "member x", none()).unwrap_err();
            assert!(refused.contains("another copy of the state"), "{refused}");
            assert!(refused.contains("member a, shared lock"), "{refused}");
            assert!(refused.contains("hub.lock.copy"), "{refused}");
            // The refused Hub left nothing behind: it is not in the lock.
            drop(first);
            let second = HubLock::take(dir.path(), other, mode, "member x", none()).unwrap();
            assert!(second.alone(), "a stale record names no copy that runs");
            let refused = HubLock::take(dir.path(), &a, mode, "member a", none()).unwrap_err();
            assert!(refused.contains("another copy of the state"), "{refused}");
            drop(second);
        }
        HubLock::take(dir.path(), &a, mode, "member a", none()).unwrap();
    }

    /// [6.4-J, C89, C104] `hub.lock` stays exclusive between a Hub on SQLite
    /// and the members of a copy, and a member inside the cluster (6.4-D,
    /// shared) is kept out by them too: the installation's file and the
    /// copy's keep each other out, in both orders of start.
    #[test]
    fn the_installations_lock_and_a_copys_keep_each_other_out_in_both_orders() {
        let dir = tempfile::tempdir().unwrap();
        let (copy, shared) = copy("db.example.org", SYSTEM);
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
            assert!(refused.contains(OUTSIDE_NAME), "{refused}");
            assert!(refused.contains("outside, shared lock"), "{refused}");
            drop(member);
        }
        // A member inside, on PostgreSQL, is shared among its replicas and
        // refused beside the members outside, and they beside it.
        let (inside, mode) = scope_for(false, &postgres("db.example.org", "openseat"), "");
        assert_eq!((inside.clone(), mode), (Scope::Installation, Mode::Shared));
        let replica = HubLock::take(dir.path(), &inside, mode, "pod 0", none()).unwrap();
        let other = HubLock::take(dir.path(), &inside, mode, "pod 1", none()).unwrap();
        assert!(replica.alone() && !other.alone());
        assert!(HubLock::take(dir.path(), &copy, shared, "outside", none()).is_err());
        drop((replica, other));
        // SQLite outside: exclusive, installation: refused beside members.
        let (scope, mode) = scope_for(true, &openseat_types::config::DatabaseConfig::default(), "");
        assert_eq!(
            (scope.clone(), mode),
            (Scope::Installation, Mode::Exclusive)
        );
        let member = HubLock::take(dir.path(), &copy, shared, "outside", none()).unwrap();
        assert!(HubLock::take(dir.path(), &scope, mode, "sqlite", none()).is_err());
        // An offline sweep (exclusive, installation) is refused too.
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

    /// [6.4-J] A probe that cannot be made refuses the start and names the
    /// error: a rival file that is a link, or is no file a lock can be
    /// taken on, is never taken for free.
    #[test]
    fn a_probe_that_cannot_be_made_refuses_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let (copy, shared) = copy("db.example.org", SYSTEM);
        // A directory in the place of hub.lock.
        std::fs::create_dir(dir.path().join(LOCK_NAME)).unwrap();
        let refused = HubLock::take(dir.path(), &copy, shared, "outside", none()).unwrap_err();
        assert!(refused.contains("hub.lock"), "{refused}");
        assert!(refused.contains("the Hub does not"), "{refused}");
        std::fs::remove_dir(dir.path().join(LOCK_NAME)).unwrap();
        // A link in the place of the other file.
        let _ = std::fs::remove_file(dir.path().join(OUTSIDE_NAME));
        std::fs::write(dir.path().join("elsewhere"), b"").unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), dir.path().join(OUTSIDE_NAME))
            .unwrap();
        let refused = HubLock::take(
            dir.path(),
            &Scope::Installation,
            Mode::Exclusive,
            "i",
            none(),
        )
        .unwrap_err();
        assert!(refused.contains(OUTSIDE_NAME), "{refused}");
        assert!(refused.contains("the Hub does not"), "{refused}");
    }

    /// [6.4-J] A Hub of release 6.4-D inside the cluster, on another
    /// database on the same volume, takes `hub.lock` shared and no
    /// admission. A member outside that is already running finds it at its
    /// next confirmation and ends; with `hub.lock` free, or admission held
    /// by a Hub that is starting, it goes on.
    #[test]
    fn a_member_outside_ends_when_an_inside_hub_of_another_database_takes_hub_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (copy, shared) = copy("db.example.org", SYSTEM);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let member = HubLock::take_admitted(
            dir.path(),
            &copy,
            shared,
            "member outside",
            lost_into(&seen),
        )
        .unwrap();
        assert!(watch_installation_lock(dir.path()).is_ok(), "hub.lock free");
        // The 6.4-D Hub: shared, no admission, no look at 6.4-J's files.
        let inside = open_lock(&dir.path().join(LOCK_NAME), true).unwrap();
        rustix::fs::flock(&inside, rustix::fs::FlockOperation::NonBlockingLockShared).unwrap();
        // A Hub that is starting holds admission: the look is for next time.
        member.release_admission();
        let starting = admit(dir.path(), "another, starting", Duration::from_secs(1)).unwrap();
        assert!(watch_installation_lock(dir.path()).is_ok(), "skipped");
        drop(starting);
        let found = watch_installation_lock(dir.path()).unwrap_err();
        let text = failure_text(&dir.path().join(OUTSIDE_NAME), &found);
        assert!(text.contains("not a member of this copy"), "{text}");
        assert!(text.contains(LOCK_NAME), "{text}");
        // As the confirmations run it: the gate shuts and the Hub ends.
        let confirm = OnFile {
            file: Arc::new(open_lock(&dir.path().join(OUTSIDE_NAME), true).unwrap()),
            holder: "member outside".to_owned(),
            watch: Some(dir.path().to_owned()),
        };
        let lost = HubLock::start(
            &dir.path().join(OUTSIDE_NAME),
            Mode::Shared,
            confirm,
            boot_clock(),
            Duration::from_millis(20),
            lost_into(&seen),
        );
        // The first confirmation looks at nothing; a later one does.
        let lost = lost.unwrap();
        let end = std::time::Instant::now() + WAIT;
        while seen.lock().unwrap().is_empty() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let ended = seen.lock().unwrap().clone();
        assert_eq!(ended.len(), 1, "{ended:?}");
        assert!(ended[0].contains("not a member of this copy"), "{ended:?}");
        assert!(lost.fence().check().is_err());
        // Let go: the look finds hub.lock free again.
        rustix::fs::flock(&inside, rustix::fs::FlockOperation::Unlock).unwrap();
        assert!(watch_installation_lock(dir.path()).is_ok());
    }

    /// [6.4-J] A look at `hub.lock` that cannot be made ends the Hub, as a
    /// confirmation that cannot be made does.
    #[test]
    fn a_look_at_hub_lock_that_cannot_be_made_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(LOCK_NAME)).unwrap();
        let found = watch_installation_lock(dir.path()).unwrap_err();
        let text = failure_text(&dir.path().join(OUTSIDE_NAME), &found);
        assert!(text.contains("cannot be"), "{text}");
    }

    /// [6.4-J] Admission is one Hub at a time: while a Hub holds it (it is
    /// settling its epoch) another waits, and refuses naming the holder when
    /// it waits too long; once it is let go the other is admitted.
    #[test]
    fn admission_lets_one_hub_start_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let (copy, shared) = copy("db.example.org", SYSTEM);
        let first = HubLock::take_admitted(dir.path(), &copy, shared, "member a", none()).unwrap();
        let refused = HubLock::take_waiting(
            dir.path(),
            &copy,
            shared,
            "member b",
            none(),
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(refused.contains("hub.lock.admit"), "{refused}");
        assert!(refused.contains("member a"), "{refused}");
        first.release_admission();
        first.release_admission();
        let second = HubLock::take_waiting(
            dir.path(),
            &copy,
            shared,
            "member b",
            none(),
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(!second.alone());
    }

    /// [6.4-J, C96 (3)] Members started together: each takes its lock under
    /// admission and settles its epoch before the next is admitted. Only
    /// the first is alone, it raises the floor to its epoch, and every
    /// later member takes at least the floor: none is below the floor
    /// that is there at the end.
    #[test]
    fn members_started_together_have_one_alone_and_none_below_the_floor() {
        for round in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let (copy, shared) = copy("db.example.org", SYSTEM);
            let floor = Arc::new(Mutex::new(0i64));
            let clock = Arc::new(AtomicU64::new(1_000));
            let mut threads = Vec::new();
            for member in 0..4 {
                let (path, copy, floor, clock) = (
                    dir.path().to_owned(),
                    copy.clone(),
                    Arc::clone(&floor),
                    Arc::clone(&clock),
                );
                threads.push(std::thread::spawn(move || {
                    let lock = HubLock::take_waiting(
                        &path,
                        &copy,
                        shared,
                        &format!("member {member}"),
                        none(),
                        WAIT,
                    )
                    .unwrap();
                    // The epoch follows the clock, and a clock that is
                    // behind the floor is lifted to it by a joiner.
                    let own = i64::try_from(clock.fetch_add(10, Ordering::SeqCst)).unwrap();
                    let epoch = {
                        let mut floor = floor.lock().unwrap();
                        if lock.alone() {
                            *floor = (*floor).max(own);
                            own
                        } else {
                            own.max(*floor)
                        }
                    };
                    std::thread::sleep(Duration::from_millis(30));
                    lock.release_admission();
                    (lock, epoch)
                }));
            }
            let held: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            let final_floor = *floor.lock().unwrap();
            assert_eq!(
                held.iter().filter(|(l, _)| l.alone()).count(),
                1,
                "round {round}: exactly one is alone"
            );
            for (_, epoch) in &held {
                assert!(
                    *epoch >= final_floor,
                    "round {round}: {epoch} < {final_floor}"
                );
            }
        }
    }

    /// [6.4-J] The copy's id is made of how the database is named and of the
    /// server's system identifier: the same give the same id, any
    /// difference a different one, and the host's case does not matter.
    #[test]
    fn a_copys_id_follows_how_the_database_is_named_and_the_server() {
        let base = postgres("db.example.org", "openseat");
        let id = |d: &openseat_types::config::DatabaseConfig| copy_id(d, SYSTEM);
        assert_eq!(id(&base), id(&postgres("DB.example.org", "openseat")));
        assert_eq!(id(&base).len(), 16);
        assert_ne!(id(&base), id(&postgres("db.example.org", "other")));
        assert_ne!(id(&base), id(&postgres("192.0.2.10", "openseat")));
        assert_ne!(id(&base), copy_id(&base, "7399999999999999999"));
        let mut port = base.clone();
        port.port = 6543;
        assert_ne!(id(&base), id(&port));
        let mut schema = base.clone();
        schema.schema = "other".to_owned();
        assert_ne!(id(&base), id(&schema));
    }

    /// [6.4-J] What a Hub takes follows where it runs and its database.
    #[test]
    fn the_scope_follows_where_the_hub_runs_and_its_database() {
        let sqlite = openseat_types::config::DatabaseConfig::default();
        let pg = postgres("db.example.org", "openseat");
        assert_eq!(
            scope_for(false, &sqlite, ""),
            (Scope::Installation, Mode::Exclusive)
        );
        assert_eq!(
            scope_for(true, &sqlite, ""),
            (Scope::Installation, Mode::Exclusive)
        );
        assert_eq!(
            scope_for(false, &pg, ""),
            (Scope::Installation, Mode::Shared)
        );
        assert_eq!(
            scope_for(true, &pg, SYSTEM),
            (Scope::Copy(copy_id(&pg, SYSTEM)), Mode::Shared)
        );
    }

    /// [6.4-J] A scope names one file and the other scope's file by fixed
    /// names: no directory is listed to find a rival.
    #[test]
    fn each_scope_names_its_file_and_its_rival_by_fixed_names() {
        let dir = Path::new("/data");
        assert_eq!(Scope::Installation.file(dir), dir.join("hub.lock"));
        assert_eq!(Scope::Installation.rival(dir), dir.join("hub.lock.outside"));
        let scope = Scope::Copy("aaaa".to_owned());
        assert_eq!(scope.file(dir), dir.join("hub.lock.outside"));
        assert_eq!(scope.rival(dir), dir.join("hub.lock"));
    }
}
