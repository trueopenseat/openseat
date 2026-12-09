//! A Hub as a member of its database's cluster (stage 5, piece 5.2a2).
//!
//! A serving Hub no longer holds the `hub` lease: it joins. Every start
//! makes a new row in `nodes`, and the Hub writes through the handle of
//! that member, which the store fences (C81, C96). An installation with
//! one node is a cluster of one.
//!
//! In this order at a start: the lock on `member.lock` in the runtime
//! directory ([`RuntimeLock`], C93); the rows of the node's name compared
//! with this host ([`case_of`], the table of "A successor on the same
//! host"); the joining transaction, with its waits; the heartbeat, every
//! five seconds on the hold's own connection; and, once the Hub's checks
//! are over, the activation.
//!
//! **One member only** (C90). A build without the feature
//! `cluster-preview` joins with the rule "alone": while another member
//! with a fresh heartbeat exists that this process cannot succeed, it
//! waits 35 seconds and stops with `storage.database_in_use`. No release
//! is built with the feature.
//!
//! **Rejoining** (C92). A Hub whose heartbeat answers "gone" was declared
//! gone. It is the same process, with what it runs still in its memory.
//! It cancels the work of the earlier member, joins as a new member,
//! takes back what it may keep, and is `active` again. Until its new row
//! is decided it answers its readiness as it did before.

use crate::mounts::{Kind, MountFacts};
use openseat_secrets::Keys;
use openseat_store::model::EndedDeployment;
use openseat_store::model::{
    Beat, Beaten, EndedWhy, HostMark, JoinRefused, JoinRule, Member, MemberActivated, MemberState,
    Millis, NewMember, NodeId, Release,
};
use openseat_store::repo::{MemberRepo, StoreError};
use openseat_store::{DatabaseKind, Follow, HeldMember, HubStore, MemberHold, lease_clock};
use openseat_types::ErrorCode;
use openseat_types::api::meta::ContentMode;
use openseat_types::config::{BackendConfig, HubConfig};
use openseat_types::paths::Layout;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// The lock file in the runtime directory (C93).
pub const LOCK_FILE: &str = "member.lock";
/// How often a member sends its heartbeat.
pub const BEAT_EVERY: Duration = Duration::from_secs(5);
/// How often a heartbeat that failed is tried again.
const BEAT_RETRY: Duration = Duration::from_secs(1);
/// After how long since the last heartbeat that succeeded was sent the
/// Hub starts no work; the store sends no write past then (C96).
pub const STOP_WORK_AFTER: Duration = openseat_store::hold::MEMBER_WRITES_FOR;
/// How long a joining Hub waits for a command's lease, and, under the
/// rule "alone", for another member to end (C90): as the second Hub of
/// 5.1 waited for the `hub` lease.
pub const ALONE_WAIT: Duration = crate::database::START_WAIT;
/// How long a joining Hub waits for a fresh row of its own name, which
/// it cannot succeed, to become stale (C106).
pub const NAME_WAIT: Duration = Duration::from_secs(45);
/// How long a node that rejoins keeps asking a database that does not
/// answer; and how long a member that joined, at a start or at a rejoin,
/// keeps asking to become active (C120(2)).
const REJOIN_PATIENCE: Duration = Duration::from_secs(3600);
/// How often a rejoin makes the checks of the shared directory again
/// while the directory does not answer (C123(2)).
const CHECK_AGAIN: Duration = Duration::from_secs(5);

/// Whether this build joins with the rule "alone" (C90): every build but
/// one made with the feature `cluster-preview`, which only the tests and
/// the cluster harness use.
pub const ALONE: bool = !cfg!(feature = "cluster-preview");

/// The wait of §4 for a run grace: after it, what a node that went silent
/// ran has been stopped by its deadlines. A row that ended as `silent`
/// longer ago is not taken back at a start (C100). It is the deployer's
/// (C118(8)).
pub use openseat_deploy::janitor::wait_of;

// ---------------------------------------------------------------------
// The lock in the runtime directory.

/// The exclusive lock on `member.lock` in the local runtime directory,
/// held for the life of the process (C93). The file is made if it is
/// absent and never removed; no child inherits it. What proves that an
/// earlier process of the node has ended is that this process holds the
/// lock on the file whose numbers the earlier member's row has.
///
/// A process holds the lock once. A Hub that is built in a process whose
/// earlier Hub has stopped (its store is closed) takes the lock over
/// from that Hub, whatever still keeps the earlier Hub's values: the
/// tests build Hubs so, one after another in one process. An earlier Hub
/// of the process that has not stopped refuses the next one, as another
/// process would.
pub struct RuntimeLock {
    held: Arc<HeldFile>,
    /// Which taking of the file this value is: the file's `owner` while
    /// this value holds the lock.
    taking: u64,
    path: PathBuf,
    dev: u64,
    ino: u64,
}

/// A lock file this process holds locked.
struct HeldFile {
    file: Mutex<std::fs::File>,
    dev: u64,
    ino: u64,
    /// The taking that holds the lock now; 0 once it was given up.
    owner: AtomicU64,
    /// Whether the Hub that holds the lock has stopped.
    over: Mutex<Option<Box<dyn Fn() -> bool + Send + Sync>>>,
}

/// The lock files this process holds, for a Hub built after another in
/// the same process.
static HELD: Mutex<Vec<std::sync::Weak<HeldFile>>> = Mutex::new(Vec::new());

/// Why the lock was not taken.
#[derive(Debug)]
pub enum LockRefused {
    /// Another process holds it: the member's id and the process number
    /// that the file names, for the message only.
    Held {
        path: PathBuf,
        id: Option<String>,
        pid: Option<u32>,
    },
    /// The file cannot be made or opened.
    Io(String),
}

impl LockRefused {
    /// The refusal of a start, with its code.
    pub fn message(&self) -> String {
        match self {
            LockRefused::Held { path, id, pid } => {
                let who = match (pid, id) {
                    (Some(pid), Some(id)) => format!("the process {pid} (member {id})"),
                    (Some(pid), None) => format!("the process {pid}"),
                    _ => "another process".to_owned(),
                };
                format!(
                    "{who} holds the lock on {}: a Hub of this node is running on this host, \
                     and two Hubs cannot have one name on one host. Stop that Hub first. A \
                     process that cannot end, because it waits on a mount that does not answer, \
                     holds the lock until the host restarts ({})",
                    path.display(),
                    ErrorCode::NodeNameTaken.as_str()
                )
            }
            LockRefused::Io(why) => format!(
                "{why}. The Hub needs its lock file `member.lock` in a directory on this \
                 machine that it can write: make that directory for the Hub's user, or name \
                 another with `node.runtime_dir` ({})",
                ErrorCode::NodeRuntimeDir.as_str()
            ),
        }
    }
}

impl RuntimeLock {
    /// Takes the lock in the runtime directory of `layout`.
    pub fn take(layout: &Layout) -> Result<RuntimeLock, LockRefused> {
        Self::take_at(&layout.member_lock())
    }

    /// Takes the lock on the file at `path`.
    pub fn take_at(path: &Path) -> Result<RuntimeLock, LockRefused> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                LockRefused::Io(format!(
                    "the runtime directory {} cannot be made: {e}",
                    dir.display()
                ))
            })?;
        }
        // The standard library opens every file so that no child
        // inherits it. A link in the file's place is not followed.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)
            .map_err(|e| {
                LockRefused::Io(format!(
                    "the lock file {} cannot be opened: {e}",
                    path.display()
                ))
            })?;
        match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(e) if e == rustix::io::Errno::WOULDBLOCK => {
                if let Some(lock) = Self::take_over(&file, path) {
                    return Ok(lock);
                }
                let (id, pid) = read_note(&file);
                return Err(LockRefused::Held {
                    path: path.to_owned(),
                    id,
                    pid,
                });
            }
            Err(e) => {
                return Err(LockRefused::Io(format!(
                    "the lock file {} cannot be locked: {e}",
                    path.display()
                )));
            }
        }
        let meta = file.metadata().map_err(|e| {
            LockRefused::Io(format!(
                "the lock file {} cannot be looked at: {e}",
                path.display()
            ))
        })?;
        let held = Arc::new(HeldFile {
            file: Mutex::new(file),
            dev: meta.dev(),
            ino: meta.ino(),
            owner: AtomicU64::new(1),
            over: Mutex::new(None),
        });
        {
            let mut all = locked(&HELD);
            all.retain(|known| known.strong_count() > 0);
            all.push(Arc::downgrade(&held));
        }
        let lock = RuntimeLock {
            held,
            taking: 1,
            path: path.to_owned(),
            dev: meta.dev(),
            ino: meta.ino(),
        };
        lock.note(None);
        Ok(lock)
    }

    /// The lock on `file`, which is held, taken over from an earlier Hub
    /// of this process that has stopped. `None` when another process
    /// holds it, or a Hub of this process that has not stopped.
    fn take_over(file: &std::fs::File, path: &Path) -> Option<RuntimeLock> {
        let meta = file.metadata().ok()?;
        let held = locked(&HELD)
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .find(|held| held.dev == meta.dev() && held.ino == meta.ino())?;
        let taking = {
            let mut over = locked(&held.over);
            let stopped = over.as_ref().is_some_and(|over| over());
            if !stopped || held.owner.load(Ordering::SeqCst) == 0 {
                // Given up (0) means that another process holds it now.
                return None;
            }
            *over = None;
            held.owner.fetch_add(1, Ordering::SeqCst) + 1
        };
        let lock = RuntimeLock {
            held,
            taking,
            path: path.to_owned(),
            dev: meta.dev(),
            ino: meta.ino(),
        };
        lock.note(None);
        Some(lock)
    }

    /// Says how the lock learns that its Hub has stopped: from then on a
    /// Hub built in this process may take the lock over.
    pub fn over_when(&self, over: impl Fn() -> bool + Send + Sync + 'static) {
        if self.holds() {
            *locked(&self.held.over) = Some(Box::new(over));
        }
    }

    /// Whether this value holds the lock: not once it gave it up, nor
    /// once a later Hub of the process took it over.
    fn holds(&self) -> bool {
        self.held.owner.load(Ordering::SeqCst) == self.taking
    }

    /// The file's device and inode numbers.
    pub fn numbers(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes who holds the lock into the file, for the message of a
    /// process that finds it held. Nothing reads it for a decision.
    /// Gives the lock up before the process ends: at an orderly stop,
    /// once the Hub has tried to end its member's row and its handles
    /// are shut, so that nothing more is written as that member. The row
    /// may not be ended then (the database could not be reached): the
    /// lock is free all the same, and the process ends next. A Hub that
    /// is built again in the same process, as the tests build it, then
    /// takes the lock anew.
    pub fn unlock(&self) {
        // Not the lock of a later Hub of this process.
        if self
            .held
            .owner
            .compare_exchange(self.taking, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let file = locked(&self.held.file);
        if let Err(e) = rustix::fs::flock(&*file, rustix::fs::FlockOperation::Unlock) {
            tracing::debug!("the lock on {} was not given up: {e}", self.path.display());
        }
    }

    pub fn note(&self, id: Option<&NodeId>) {
        let text = format!(
            "pid = {}\nmember = {}\n",
            std::process::id(),
            id.map_or("", NodeId::as_str)
        );
        if !self.holds() {
            return;
        }
        let mut file = locked(&self.held.file);
        let written = file
            .set_len(0)
            .and_then(|()| file.rewind())
            .and_then(|()| file.write_all(text.as_bytes()));
        if let Err(e) = written {
            tracing::debug!("the lock file {} was not written: {e}", self.path.display());
        }
    }
}

/// What a lock file says of its holder: the member and the process.
fn read_note(file: &std::fs::File) -> (Option<String>, Option<u32>) {
    let mut text = String::new();
    let _ = file.take(512).read_to_string(&mut text);
    let value = |key: &str| {
        text.lines()
            .filter_map(|line| line.split_once('='))
            .find(|(found, _)| found.trim() == key)
            .map(|(_, value)| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    (
        value("member"),
        value("pid").and_then(|pid| pid.parse().ok()),
    )
}

/// Who holds the lock file at `path`, read without taking the lock:
/// `check` and the commands do not take it (C112).
pub fn lock_holder(path: &Path) -> Option<(Option<String>, Option<u32>)> {
    let file = std::fs::File::open(path).ok()?;
    Some(read_note(&file))
}

/// How long this host was suspended since it booted: what its clock
/// that goes on in a suspension counted more than the one that stops.
pub fn suspended_for() -> Duration {
    use rustix::time::{ClockId, clock_gettime};
    let of = |id| {
        let at = clock_gettime(id);
        Duration::new(
            u64::try_from(at.tv_sec).unwrap_or(0),
            u32::try_from(at.tv_nsec).unwrap_or(0),
        )
    };
    of(ClockId::Boottime).saturating_sub(of(ClockId::Monotonic))
}

/// The warning of a start and of `check` on a host that was suspended
/// since it booted (C92).
pub fn suspended_warning() -> Option<String> {
    let stood = suspended_for();
    (stood >= Duration::from_secs(1)).then(|| {
        format!(
            "this host was suspended or paused for {} s since it booted. A node that stands \
             still can be declared gone while its runs live; nodes must not be suspended, \
             paused or snapshotted with their memory",
            stood.as_secs()
        )
    })
}

/// This boot's identifier, as the kernel gives it.
pub fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

/// When this process started, in clock ticks since boot: for a message
/// only.
fn process_started() -> u64 {
    std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|stat| {
            // After the command's name, which may hold spaces.
            let rest = stat.rsplit_once(')')?.1.to_owned();
            rest.split_whitespace().nth(19)?.parse().ok()
        })
        .unwrap_or(0)
}

/// What a member's row holds of this process and its host (C93).
pub fn host_mark(lock: &RuntimeLock) -> HostMark {
    HostMark {
        boot_id: boot_id(),
        lock_dev: lock.dev,
        lock_ino: lock.ino,
        pid: std::process::id(),
        process_started: process_started(),
    }
}

// ---------------------------------------------------------------------
// The cases of a start.

/// What a starting node is to the rows of its own name: the table of "A
/// successor on the same host" (§2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartCase {
    /// No row of the name concerns this start.
    New,
    /// The earlier process of this node has ended, and its row is not
    /// ended or was left with work running: the node is its successor.
    Succeed(NodeId),
    /// The node joins as a new member and takes back what these rows,
    /// ended while the host lived, still run (C100).
    TakeBack(Vec<NodeId>),
    /// A row that is not ended and that this host has no proof for: the
    /// joining transaction ends it once its heartbeat is stale, and the
    /// node waits for that.
    WaitThenJoin(NodeId),
}

/// Whether this host has the proof of C93 for `member`: the row has this
/// boot's identifier, and the lock file that this process holds has the
/// row's numbers. `mark` is made from a lock that is held
/// ([`host_mark`]). The process number is not looked at: it proves
/// nothing.
fn proven(member: &Member, mark: &HostMark) -> bool {
    !mark.boot_id.is_empty()
        && member.host.boot_id == mark.boot_id
        && member.host.lock_dev == mark.lock_dev
        && member.host.lock_ino == mark.lock_ino
}

/// The case of a start, from the rows of the node's name, this host's
/// mark, the wait of §4 and the database's time. It has no effect.
pub fn case_of(
    rows: &[(Member, Option<Beat>)],
    mark: &HostMark,
    wait: Duration,
    now: Millis,
) -> StartCase {
    let wait = Millis::try_from(wait.as_millis()).unwrap_or(Millis::MAX);
    // A row that can be succeeded: not ended, or left with work running
    // and not yet cleaned. The index allows one row that is not ended.
    for (member, _) in rows {
        let left_running = member.state == MemberState::Left
            && member.ended_why == Some(EndedWhy::StoppedRunning)
            && member.cleaned_at.is_none();
        if !member.state.is_ended() {
            return if proven(member, mark) {
                StartCase::Succeed(member.id.clone())
            } else {
                StartCase::WaitThenJoin(member.id.clone())
            };
        }
        if left_running && proven(member, mark) {
            return StartCase::Succeed(member.id.clone());
        }
    }
    // Rows that ended while the host lived, not longer ago than the wait.
    let mut back: Vec<&Member> = rows
        .iter()
        .map(|(member, _)| member)
        .filter(|member| {
            let silent =
                member.state == MemberState::Gone && member.ended_why == Some(EndedWhy::Silent);
            let left_cleaned = member.state == MemberState::Left
                && member.ended_why == Some(EndedWhy::StoppedRunning)
                && member.cleaned_at.is_some();
            let since = member.last_beat_at.or(member.ended_at).unwrap_or(0);
            (silent || left_cleaned) && proven(member, mark) && now.saturating_sub(since) <= wait
        })
        .collect();
    if back.is_empty() {
        return StartCase::New;
    }
    back.sort_by_key(|member| member.created_at);
    StartCase::TakeBack(back.into_iter().map(|member| member.id.clone()).collect())
}

// ---------------------------------------------------------------------
// The membership.

/// What a start gives the membership.
pub struct Facts {
    /// The node's name ([`node_name`]).
    pub name: String,
    /// For example `ubuntu 24.04 x86_64`.
    pub platform: String,
    pub lock: RuntimeLock,
    /// How long the start waits for a command's lease and, under the
    /// rule "alone", for another member: [`ALONE_WAIT`] for a Hub.
    pub wait: Duration,
    /// The Hub's directories: the member's file is written below the
    /// data directory (C104).
    pub layout: Layout,
}

/// The name this node goes by (C85).
pub fn node_name(config: &HubConfig) -> Result<String, String> {
    let host = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    config
        .node
        .resolve(config.database.is_sqlite(), &host)
        .map_err(|e| e.message)
}

/// A refusal of a join, with its code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: ErrorCode,
    pub message: String,
}

impl Refusal {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Refusal {
        Refusal {
            code,
            message: message.into(),
        }
    }

    /// The refusal as every start refusal is written.
    pub fn text(&self) -> String {
        format!("{} ({})", self.message, self.code.as_str())
    }
}

type Step = Pin<Box<dyn Future<Output = ()> + Send>>;

/// What the Hub does at the steps of a rejoin (C92). Set once, before
/// the Hub serves.
pub struct RejoinSteps {
    /// Step 1: cancels the tasks that work as the earlier member. They
    /// hold its handle, which is refused from now on.
    pub cancel: Box<dyn Fn(&NodeId) + Send + Sync>,
    /// The process is the member `now` from here on. Called before the
    /// Hub's handle follows the new member, so that nothing is stored
    /// with the earlier member's id through the new member's handle: a
    /// write between the two names the new member through the earlier
    /// one's handle, and is refused.
    pub member: Box<dyn Fn(&NodeId) + Send + Sync>,
    /// Steps 3 and 5: the Hub is the member `now`; it takes back from
    /// `earlier` what it may keep, and stops the rest.
    pub joined: Box<dyn Fn(NodeId, NodeId) -> Step + Send + Sync>,
    /// A rejoin was refused: the node stops what it runs, and exits.
    pub refused: Box<dyn Fn() -> Step + Send + Sync>,
}

/// This process as a member (C96): the hold of its row, the heartbeat,
/// and the handle that the rest of the Hub writes through.
pub struct Membership {
    kind: DatabaseKind,
    /// The handle the store was opened with: it joins, and reads.
    base: HubStore,
    name: String,
    platform: String,
    node_timeout: Duration,
    wait: Duration,
    lock: RuntimeLock,
    mark: HostMark,
    hold: tokio::sync::Mutex<Option<MemberHold>>,
    id: Mutex<NodeId>,
    /// The member's state as the database last said it.
    state: watch::Sender<MemberState>,
    /// The state that readiness answers by: unchanged through a rejoin.
    shown: watch::Sender<MemberState>,
    /// The handle of the member this process is now.
    handle: watch::Sender<HubStore>,
    /// The handle the Hub's parts hold, which follows `handle`.
    following: HubStore,
    follow: Follow,
    /// When the last heartbeat that succeeded was sent, in ms on
    /// [`lease_clock`].
    beat_sent_at: AtomicU64,
    /// Set once this process is no member and will not be one again.
    lost: watch::Sender<bool>,
    why_lost: Mutex<Option<Refusal>>,
    published: Mutex<Option<String>>,
    /// The node's own heartbeats that were written one after the other
    /// (C125(1)).
    beats: Mutex<openseat_deploy::janitor::OwnBeats>,
    steps: std::sync::OnceLock<RejoinSteps>,
    /// The row this start succeeded, and the rows it takes back from.
    succeeded: Mutex<Option<NodeId>>,
    /// How this Hub joined, until the start has said it.
    joined_as: Mutex<Option<String>>,
    takes_back: Mutex<Vec<NodeId>>,
    failing: AtomicBool,
    /// Set while a rejoin runs, in a task of its own (C120(2)).
    rejoining: AtomicBool,
    /// Set once the Hub leaves: no rejoin begins from then on.
    left: AtomicBool,
    /// The deployments the join of the start ended, until the start has
    /// written their ends (C120(3)).
    ended: Mutex<Vec<EndedDeployment>>,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    /// The fingerprints of the items of §6: what must be the same on
    /// every node of the cluster, and what is only reported (piece
    /// 5.2b3).
    fingerprints: BTreeMap<String, String>,
    /// The node's use of its data directory: the guarded threads, the
    /// state of the directory and the witness (piece 5.2b1).
    shared: Arc<crate::shared::Shared>,
}

fn ms(at: Duration) -> u64 {
    u64::try_from(at.as_millis()).unwrap_or(u64::MAX)
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What one try of the joining transaction came to.
enum Tried {
    Held(Box<MemberHold>, StartCase),
    /// Refused for now, for this reason: asked again until the wait of
    /// its kind is over.
    Wait(Waiting, Refusal),
    Refused(Refusal),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Waiting {
    /// A command holds the `hub` lease.
    Command,
    /// Another member keeps this one out under the rule "alone".
    Alone,
    /// A fresh row of this node's name that it cannot succeed.
    Name,
    /// The database did not answer.
    Database,
}

impl Membership {
    /// Joins as a new member through `store`, the handle the store was
    /// opened with, and holds the member. The heartbeat runs from now
    /// on; the member is `joining` until [`Membership::activate`]. Must
    /// be called inside a tokio runtime.
    pub async fn join(
        store: &HubStore,
        config: &HubConfig,
        facts: Facts,
    ) -> Result<Arc<Membership>, String> {
        let mark = host_mark(&facts.lock);
        if let Some(warning) = suspended_warning() {
            tracing::warn!("{warning}");
        }
        // The marker is in the message so that it is in the binary of
        // such a build, and of no other: `scripts/build-release.sh` and
        // `scripts/build-image.sh` refuse a Hub that has it.
        #[cfg(feature = "cluster-preview")]
        tracing::warn!(
            "OPENSEAT-CLUSTER-PREVIEW-BUILD: this Hub was built with the feature \
             `cluster-preview`, which no release has. Several nodes may serve one database, and \
             that is not finished: NOT FOR PRODUCTION"
        );
        let node_timeout = config.cluster.node_timeout.as_std();
        let wait = wait_of(config.cluster.run_grace.as_std());
        // The guarded threads of this node, and the mount of the data
        // directory (piece 5.2b3).
        let shared = crate::shared::Shared::new(store.kind(), facts.layout.clone());
        let mount = mount_of(&shared, &facts.layout)
            .await
            .map_err(|refusal| refusal.text())?;
        // The keys: the fingerprints of §6 need them.
        let keys = Keys::load_or_create(&config.server.keys_dir).map_err(|e| {
            format!(
                "the keys in {} cannot be used: {e}",
                config.server.keys_dir.display()
            )
        })?;
        // The fingerprints of §6: what must be the same on every node of
        // the cluster, and what is only reported.
        let prints = fingerprints(config, &keys, &mount);
        let join = Join {
            name: &facts.name,
            platform: &facts.platform,
            mark: &mark,
            node_timeout,
            wait,
            fingerprints: &prints,
        };
        let (hold, case) = join_as(store, &join, Some(facts.wait))
            .await
            .map_err(|refusal| refusal.text())?;
        facts.lock.note(Some(hold.id()));
        // A Hub whose store is closed has stopped: a Hub built after it
        // in this process may take the lock over.
        facts.lock.over_when({
            let store = store.clone();
            move || store.is_closed()
        });
        let handle = hold.store();
        let ended = hold.ended_deployments().to_vec();
        let (following, follow) = HubStore::following(&handle);
        let membership = Arc::new(Membership {
            kind: store.kind(),
            base: store.clone(),
            name: facts.name,
            platform: facts.platform,
            node_timeout,
            wait,
            lock: facts.lock,
            mark,
            id: Mutex::new(hold.id().clone()),
            state: watch::channel(MemberState::Joining).0,
            shown: watch::channel(MemberState::Joining).0,
            handle: watch::channel(handle).0,
            following,
            follow,
            beat_sent_at: AtomicU64::new(ms(hold.beat_sent_at())),
            hold: tokio::sync::Mutex::new(Some(*hold)),
            lost: watch::channel(false).0,
            why_lost: Mutex::new(None),
            published: Mutex::new(None),
            beats: Mutex::new(openseat_deploy::janitor::OwnBeats::default()),
            steps: std::sync::OnceLock::new(),
            succeeded: Mutex::new(None),
            joined_as: Mutex::new(None),
            takes_back: Mutex::new(Vec::new()),
            failing: AtomicBool::new(false),
            rejoining: AtomicBool::new(false),
            left: AtomicBool::new(false),
            ended: Mutex::new(ended),
            tasks: Mutex::new(Vec::new()),
            fingerprints: prints,
            shared,
        });
        // The trial as root is made by the helper, where a backend
        // works with it (C68, C117(8)).
        membership
            .shared
            .set_helper(crate::shared::helper_socket(config));
        // The likeness of the nodes (§6): this node against the
        // cluster. A node that differs in an item that must be the same
        // stays `joining`, with `node.mismatch` naming the item.
        if let Err(refusal) = membership.check_likeness().await {
            membership.stay_joining(&refusal).await;
            return Err(refusal.text());
        }
        *locked(&membership.joined_as) = Some(membership.note_case(&case));
        // On SQLite no heartbeat is written and nobody judges the one
        // member: nothing runs every five seconds.
        if membership.kind == DatabaseKind::Postgres {
            let weak = Arc::downgrade(&membership);
            let beating = tokio::spawn(async move {
                let mut failed = false;
                loop {
                    tokio::time::sleep(if failed { BEAT_RETRY } else { BEAT_EVERY }).await;
                    let Some(membership) = weak.upgrade() else {
                        return;
                    };
                    failed = !membership.beat().await;
                    if membership.is_lost() {
                        return;
                    }
                }
            });
            locked(&membership.tasks).push(beating.abort_handle());
            // An active member reads the files of joining members
            // through its own mount and records that it saw them (C104).
            crate::shared::witness::start(&membership);
        }
        Ok(membership)
    }

    /// Notes what the start found and gives the line that says it. The
    /// line is not written here: [`Membership::announce`] writes it once
    /// the warnings of the start are out, so that a start log still
    /// begins with them.
    fn note_case(&self, case: &StartCase) -> String {
        match case {
            StartCase::Succeed(earlier) => {
                *locked(&self.succeeded) = Some(earlier.clone());
                format!(
                    "this Hub took over from the earlier process of its node (member {earlier})"
                )
            }
            StartCase::TakeBack(rows) => {
                locked(&self.takes_back).extend(rows.iter().cloned());
                format!(
                    "this Hub joined as a new member; {} earlier row(s) of its node ended while \
                     the host lived, and what they still run is taken back",
                    rows.len()
                )
            }
            StartCase::New | StartCase::WaitThenJoin(_) => {
                "this Hub joined as a new member".to_owned()
            }
        }
    }

    /// Writes, once, how this Hub joined. The start calls it after its
    /// first warnings: the line of a backend for testing only stays the
    /// first line of a start log.
    pub fn announce(&self) {
        if let Some(line) = locked(&self.joined_as).take() {
            tracing::info!(node = %self.name, member = %self.id(), "{line}");
        }
    }

    /// The checks of the shared directory before this member becomes
    /// `active` (§3, piece 5.2b1): the mount's options, the sockets, the
    /// runtime directory, the member's own file written and synced, and
    /// the file of the oldest active member. A member that fails one
    /// stays `joining`, and the refusal has the code `node.filesystem`
    /// and names the check. Nothing is checked on SQLite.
    pub async fn check_shared(&self) -> Result<(), Refusal> {
        let (id, proof) = self.own_row().await?;
        crate::shared::before_active(&self.shared, &self.base, &id, &self.name, &proof).await
    }

    /// This member's id and the value `proof` of its row.
    async fn own_row(&self) -> Result<(NodeId, String), Refusal> {
        // The hold's lock is given up before any call on the directory.
        let found = {
            let hold = self.hold.lock().await;
            hold.as_ref()
                .map(|hold| (hold.id().clone(), hold.member().proof.clone()))
        };
        found.ok_or_else(|| {
            Refusal::new(
                ErrorCode::StorageDatabaseInUse,
                "the Hub is no member of its database's cluster any more",
            )
        })
    }

    /// The checks of the shared directory at a rejoin (C123(2)). After a
    /// cut the directory often answers later than the database. A check
    /// that failed only because the directory did not answer in time is
    /// made again, every [`CHECK_AGAIN`], until `patience` is over; any
    /// other finding is a refusal at once.
    pub async fn check_shared_patiently(&self, patience: Duration) -> Result<(), Refusal> {
        let (id, proof) = self.own_row().await?;
        crate::shared::before_active_patiently(
            &self.shared,
            &self.base,
            (&id, &self.name, &proof),
            patience,
            CHECK_AGAIN,
            || self.left.load(Ordering::SeqCst),
        )
        .await
    }

    /// The comparison of this node's fingerprints with those of the
    /// cluster (§6, piece 5.2b3): the member whose values are the
    /// cluster's is the active member that has been one longest.
    ///
    /// A difference in an item that must be the same keeps this node
    /// `joining`, with `node.mismatch` naming the item. The
    /// differences that are only reported are said in the log; the
    /// command shows them too.
    pub async fn check_likeness(&self) -> Result<(), Refusal> {
        let rows = self.base.members().await.map_err(|e| {
            Refusal::new(
                ErrorCode::StorageDatabaseUnavailable,
                format!(
                    "the members could not be read to compare this node with the cluster: {}",
                    openseat_store::repo::composed_cause(&e.to_string())
                ),
            )
        })?;
        let Some(other) = reference(&rows, Some(&self.id())) else {
            return Ok(());
        };
        // A member of an earlier release has no fingerprints: there is
        // nothing to compare with, and this node's values become the
        // cluster's.
        if other.fingerprints.is_empty() {
            return Ok(());
        }
        let found = differences(&self.fingerprints, &other.fingerprints);
        for difference in found.iter().filter(|difference| !difference.required) {
            tracing::warn!(node = %self.name, "{}", difference.text(&other.name));
        }
        let Some(difference) = found.iter().find(|difference| difference.required) else {
            return Ok(());
        };
        Err(mismatch_refusal(difference, other))
    }

    /// A node that failed a check of the shared directory stays
    /// `joining` (§3). Its Hub says why in what it publishes, with one
    /// last heartbeat, so that `openseat admin nodes` shows it; then it
    /// gives up its hold and its lock without ending its row. The row is
    /// ended by the node's next start, or by the janitor once its
    /// heartbeat has stopped.
    pub async fn stay_joining(&self, refusal: &Refusal) {
        for task in locked(&self.tasks).drain(..) {
            task.abort();
        }
        self.shared.stop();
        self.shared.add_warning(refusal.text());
        let published = self.shared.published().text();
        if let Some(hold) = self.hold.lock().await.take()
            && self.kind == DatabaseKind::Postgres
            && let Err(e) = hold.beat(Some(&published)).await
        {
            tracing::debug!("the refusal was not published: {e}");
        }
        self.lock.unlock();
    }

    /// The node's use of its data directory.
    pub fn shared(&self) -> Arc<crate::shared::Shared> {
        Arc::clone(&self.shared)
    }

    /// Whether the member is `active` now.
    pub fn is_active(&self) -> bool {
        *self.state.borrow() == MemberState::Active
    }

    /// What `/ready` answers (C103): `200` for an active member, `404`
    /// while its data directory is stuck and another member's answers,
    /// `503` for a member that is not active. Reads memory only.
    pub fn readiness(&self) -> crate::shared::Ready {
        self.shared.readiness(self.serves())
    }

    /// Sets what the Hub does at the steps of a rejoin. Once.
    pub fn set_rejoin_steps(&self, steps: RejoinSteps) {
        let _ = self.steps.set(steps);
    }

    /// Makes the member `active`, once the Hub's checks are over. While
    /// another member is active and none has seen this one, it stays
    /// `joining` and asks again each second; so it does while the
    /// database does not answer. After [`crate::shared::NOT_SEEN_AFTER`]
    /// it says so with the code `node.filesystem`, in its log and in what
    /// it publishes, and goes on waiting: a data directory that is a copy
    /// is never seen. After [`REJOIN_PATIENCE`] it gives up and says what
    /// it waited for (C120(2)): a start is refused with that, and a
    /// rejoin is refused as any other refused rejoin.
    ///
    /// A start does not wait that long where it would have been seen
    /// (C123(1)): unseen for [`crate::shared::UNSEEN_LIMIT`] while an
    /// active member with a fresh heartbeat has a directory that
    /// answers, it ends with `node.filesystem`, and its row stays
    /// `joining`.
    pub async fn activate(&self) -> Result<(), String> {
        self.activate_as(false).await
    }

    async fn activate_as(&self, rejoin: bool) -> Result<(), String> {
        let started = tokio::time::Instant::now();
        let mut said = false;
        let mut said_unanswered = false;
        let mut warned: Option<std::time::Instant> = None;
        loop {
            let answer = {
                let hold = self.hold.lock().await;
                let Some(hold) = hold.as_ref() else {
                    return Err(self.left_text());
                };
                hold.activate().await
            };
            // What this try waited for, if it was not answered for good.
            let waited_for = match answer {
                Ok(MemberActivated::Yes) => {
                    self.shared.set_not_seen(false);
                    self.state.send_replace(MemberState::Active);
                    self.shown.send_replace(MemberState::Active);
                    let id = self.id();
                    if let Err(e) = self
                        .following
                        .record_node_event("node.joined", id.as_str(), &self.name)
                        .await
                    {
                        tracing::debug!("the event `node.joined` was not recorded: {e}");
                    }
                    return Ok(());
                }
                Ok(MemberActivated::NotSeen) => {
                    if !said {
                        tracing::info!(
                            node = %self.name,
                            "waiting until an active member of the cluster has seen this node"
                        );
                        said = true;
                    }
                    if started.elapsed() >= crate::shared::NOT_SEEN_AFTER
                        && warned.is_none_or(|at| at.elapsed() >= Duration::from_secs(60))
                    {
                        warned = Some(std::time::Instant::now());
                        self.shared.set_not_seen(true);
                        tracing::error!(node = %self.name, "{}", crate::shared::not_seen_text());
                    }
                    if crate::shared::unseen_ends(started.elapsed(), rejoin, true)
                        && self.another_answers().await
                    {
                        // A node on a copy does not wait for its chance.
                        let refusal = Refusal::new(
                            ErrorCode::NodeFilesystem,
                            format!(
                                "{}. This start ends after {} s: an active member whose data \
                                 directory answers would have seen this node by now",
                                crate::shared::not_seen_text(),
                                crate::shared::UNSEEN_LIMIT.as_secs()
                            ),
                        );
                        self.stay_joining(&refusal).await;
                        return Err(refusal.text());
                    }
                    Refusal::new(
                        ErrorCode::NodeFilesystem,
                        format!(
                            "an active member of the cluster to see this node, and none did \
                             (the check `{}` of the data directory)",
                            crate::shared::checks::SEEN
                        ),
                    )
                }
                Ok(MemberActivated::Ended) => {
                    return Err(Refusal::new(
                        ErrorCode::StorageDatabaseInUse,
                        format!(
                            "the member `{}` of the node `{}` was ended before it became active",
                            self.id(),
                            self.name
                        ),
                    )
                    .text());
                }
                Err(e) if !e.is_lasting() => {
                    if said_unanswered {
                        tracing::debug!("the member could not be made active yet: {e}");
                    } else {
                        tracing::warn!(
                            "the member could not be made active yet: {e}; asked again each \
                             second for up to {} s",
                            REJOIN_PATIENCE.as_secs()
                        );
                        said_unanswered = true;
                    }
                    Refusal::new(
                        ErrorCode::StorageDatabaseUnavailable,
                        format!(
                            "the database to make it active, and the last answer was: {}",
                            openseat_store::repo::composed_cause(&e.to_string())
                        ),
                    )
                }
                Err(e) => return Err(crate::database::store_refusal(&e)),
            };
            if self.is_lost() {
                return Err(self.left_text());
            }
            if started.elapsed() >= REJOIN_PATIENCE {
                return Err(Refusal::new(
                    waited_for.code,
                    format!(
                        "the member `{}` of the node `{}` did not become active within {} s: \
                         it waited for {}",
                        self.id(),
                        self.name,
                        REJOIN_PATIENCE.as_secs(),
                        waited_for.message
                    ),
                )
                .text());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Whether another member is `active` with a fresh heartbeat that
    /// says that its data directory answers. "No" when the database
    /// does not say.
    async fn another_answers(&self) -> bool {
        let read = tokio::time::timeout(Duration::from_secs(5), async {
            let rows = self.base.members().await?;
            let now = self.base.database_now().await?;
            Ok::<_, openseat_store::repo::StoreError>(crate::shared::another_answers(
                &rows,
                &self.id(),
                now,
                0,
            ))
        })
        .await;
        matches!(read, Ok(Ok(true)))
    }

    /// The member's id: a new one after a rejoin.
    pub fn id(&self) -> NodeId {
        locked(&self.id).clone()
    }

    /// The node's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn kind(&self) -> DatabaseKind {
        self.kind
    }

    /// The member's state, as the database last said it.
    pub fn state(&self) -> watch::Receiver<MemberState> {
        self.state.subscribe()
    }

    /// The handle of the member this process is now; a new one after a
    /// rejoin (C96). A task that works as the member keeps the handle it
    /// took when it started.
    pub fn store(&self) -> watch::Receiver<HubStore> {
        self.handle.subscribe()
    }

    /// The handle that the parts of the Hub hold for its life: it writes
    /// as the member the process is now, and a task run inside
    /// [`openseat_store::pin_task`] keeps the member it started as.
    pub fn following(&self) -> HubStore {
        self.following.clone()
    }

    /// When the last heartbeat that succeeded was sent, on
    /// [`lease_clock`].
    pub fn beat_sent_at(&self) -> Duration {
        Duration::from_millis(self.beat_sent_at.load(Ordering::SeqCst))
    }

    /// How long since the last heartbeat that succeeded was sent; zero on
    /// SQLite.
    pub fn age(&self) -> Duration {
        if self.kind == DatabaseKind::Sqlite {
            return Duration::ZERO;
        }
        lease_clock().saturating_sub(self.beat_sent_at())
    }

    /// Whether the Hub may start work and write: it is a member that is
    /// `active`, and its last heartbeat is young enough. A draining
    /// member takes no new work.
    ///
    /// A node whose data directory is stuck takes no new instance, run
    /// or build (C74). This reads the state from memory. On SQLite the
    /// state of the directory never stops the node's work (C128(1)):
    /// no call has a limit there and nothing tries the directory, so
    /// nothing would say that it answers again.
    pub fn can_work(&self) -> bool {
        !self.is_lost()
            && *self.state.borrow() == MemberState::Active
            && self.age() <= STOP_WORK_AFTER
            && !self.shared.stops_work()
    }

    /// Whether `/ready` may answer `200`: the member is `active`, or it
    /// is rejoining and was active before (C92).
    pub fn serves(&self) -> bool {
        !self.is_lost() && *self.shown.borrow() == MemberState::Active
    }

    /// Whether this process is no member and will not be one again.
    pub fn is_lost(&self) -> bool {
        *self.lost.borrow()
    }

    /// Ends with `true` once this process is no member for good.
    pub fn lost(&self) -> watch::Receiver<bool> {
        self.lost.subscribe()
    }

    /// Why the Hub left, as its last line says it.
    pub fn left_text(&self) -> String {
        locked(&self.why_lost).as_ref().map_or_else(
            || {
                format!(
                    "the Hub left: it is no member of its database's cluster any more ({})",
                    ErrorCode::StorageDatabaseInUse.as_str()
                )
            },
            |refusal| format!("the Hub left: {}", refusal.text()),
        )
    }

    /// Whether this node's own heartbeats cover `cluster.node_timeout`
    /// at `database_now`, the database's time: they were written one
    /// after the other, no two further apart than two beats, over the
    /// node timeout and up to then. It is what the janitor needs before
    /// it judges another node (C4, C118(1), C125(1)). All the times are
    /// the database's (C130(1)): the node's own clock may have stood
    /// still while the node was paused.
    pub fn beats_on_time(&self, database_now: Millis) -> bool {
        locked(&self.beats).cover(database_time(database_now), self.node_timeout)
    }

    /// What the next heartbeats publish, in place of the state of the
    /// node's data directory and its warnings
    /// ([`crate::shared::Published`]), which they publish otherwise.
    pub fn publish(&self, published: Option<String>) {
        *locked(&self.published) = published;
    }

    /// The row this start succeeded, if it is a successor.
    pub fn succeeded(&self) -> Option<NodeId> {
        locked(&self.succeeded).clone()
    }

    /// The rows this start takes back from (C100).
    pub fn takes_back(&self) -> Vec<NodeId> {
        locked(&self.takes_back).clone()
    }

    /// The deployments that the join of this start ended in the
    /// database, with the members it ended (C120(3)). The start takes
    /// them once and writes the end of each.
    pub fn take_ended_deployments(&self) -> Vec<EndedDeployment> {
        std::mem::take(&mut *locked(&self.ended))
    }

    /// One heartbeat. Whether it succeeded.
    async fn beat(self: &Arc<Self>) -> bool {
        // From memory: a heartbeat touches nothing on the data directory
        // (C74).
        let published = locked(&self.published)
            .clone()
            .or_else(|| Some(self.shared.published().text()));
        let was_late = self.age() > STOP_WORK_AFTER;
        let answer = {
            let hold = self.hold.lock().await;
            let Some(hold) = hold.as_ref() else {
                return true;
            };
            let answer = hold.beat(published.as_deref()).await;
            if matches!(answer, Ok(Beaten::Is(..))) {
                self.beat_sent_at
                    .store(ms(hold.beat_sent_at()), Ordering::SeqCst);
            }
            if note_beat(&mut locked(&self.beats), &answer, self.node_timeout) {
                tracing::info!(
                    node = %self.name,
                    "this node's heartbeats were not written one after the other: one was \
                     late or was not accepted. The node judges no other node until its \
                     heartbeats cover `cluster.node_timeout` again"
                );
            }
            answer
        };
        match answer {
            Ok(Beaten::Is(state, _)) => {
                self.failing.store(false, Ordering::SeqCst);
                // `joining` becomes `active` by the activation alone.
                if state == MemberState::Draining && *self.state.borrow() != state {
                    tracing::info!(node = %self.name, "this node is draining: it takes no new work");
                    self.state.send_replace(state);
                    self.shown.send_replace(state);
                }
                if was_late {
                    tracing::info!(
                        "the heartbeat is answered again: this Hub starts work and writes again"
                    );
                }
                true
            }
            Ok(Beaten::Gone) => {
                // The rejoin runs in a task of its own (C120(2)): this
                // task goes on and sends the heartbeat of the new member
                // while the rejoin waits to become active. A rejoin that
                // runs already ends by what the database says of its
                // member.
                // Under the lock of the tasks: a Hub that leaves stops them
                // under it, and no rejoin begins after that.
                let mut tasks = locked(&self.tasks);
                if !self.left.load(Ordering::SeqCst) && !self.rejoining.swap(true, Ordering::SeqCst)
                {
                    let membership = Arc::clone(self);
                    let rejoining = tokio::spawn(async move {
                        membership.rejoin().await;
                        membership.rejoining.store(false, Ordering::SeqCst);
                    });
                    tasks.retain(|task| !task.is_finished());
                    tasks.push(rejoining.abort_handle());
                }
                drop(tasks);
                true
            }
            Err(e) => {
                let age = self.age();
                let first = !self.failing.swap(true, Ordering::SeqCst);
                if !was_late && age > STOP_WORK_AFTER {
                    tracing::error!(
                        "the last heartbeat that was answered was sent {} s ago: this Hub starts \
                         no work and answers writes 503 until one is answered; its apps and jobs \
                         keep running ({e})",
                        age.as_secs()
                    );
                } else if first {
                    tracing::warn!("the heartbeat was not answered: {e}; tried again each second");
                }
                false
            }
        }
    }

    /// The five steps of a rejoin (C92).
    async fn rejoin(self: &Arc<Self>) {
        let earlier = self.id();
        tracing::warn!(
            node = %self.name,
            "the member `{earlier}` was declared gone: this Hub rejoins as a new member. What \
             it runs keeps running"
        );
        // Step 1: no write as the earlier member. Its handle is refused
        // from now on; the tasks that hold it are cancelled.
        self.state.send_replace(MemberState::Gone);
        *self.hold.lock().await = None;
        if let Some(steps) = self.steps.get() {
            (steps.cancel)(&earlier);
        }
        // Step 2: a new member row, and a new handle.
        let join = Join {
            name: self.name.as_str(),
            platform: &self.platform,
            mark: &self.mark,
            node_timeout: self.node_timeout,
            wait: self.wait,
            fingerprints: &self.fingerprints,
        };
        let joined = join_as(&self.base, &join, None).await;
        let (hold, case) = match joined {
            Ok(joined) => joined,
            Err(refusal) => {
                // Step 4's refusal: the node stops what it runs and
                // exits with the code.
                tracing::error!("this Hub could not rejoin and leaves: {}", refusal.text());
                if let Some(steps) = self.steps.get() {
                    (steps.refused)().await;
                }
                *locked(&self.why_lost) = Some(refusal);
                self.shown.send_replace(MemberState::Gone);
                self.lost.send_replace(true);
                return;
            }
        };
        let now = hold.id().clone();
        self.lock.note(Some(&now));
        *locked(&self.id) = now.clone();
        self.beat_sent_at
            .store(ms(hold.beat_sent_at()), Ordering::SeqCst);
        locked(&self.beats).clear();
        let handle = hold.store();
        if let Some(steps) = self.steps.get() {
            (steps.member)(&now);
        }
        self.follow.set(&handle);
        self.handle.send_replace(handle);
        *self.hold.lock().await = Some(*hold);
        self.state.send_replace(MemberState::Joining);
        if let StartCase::TakeBack(rows) = &case {
            *locked(&self.takes_back) = rows.clone();
        }
        // Step 3: what the node must not run is stopped, before anything
        // else; what it may keep is moved to its new id.
        if let Some(steps) = self.steps.get() {
            (steps.joined)(earlier.clone(), now.clone()).await;
        }
        // Step 4: the checks of likeness (§6) and of the shared
        // directory run again: the new member writes its file, reads
        // the oldest member's, and waits to be seen again (C117(12)).
        if let Err(refusal) = self.check_likeness().await {
            tracing::error!("this Hub could not rejoin and leaves: {}", refusal.text());
            if let Some(steps) = self.steps.get() {
                (steps.refused)().await;
            }
            *locked(&self.why_lost) = Some(refusal);
            self.shown.send_replace(MemberState::Gone);
            self.lost.send_replace(true);
            return;
        }
        if let Err(refusal) = self.check_shared_patiently(REJOIN_PATIENCE).await {
            tracing::error!("this Hub could not rejoin and leaves: {}", refusal.text());
            if let Some(steps) = self.steps.get() {
                (steps.refused)().await;
            }
            *locked(&self.why_lost) = Some(refusal);
            self.shown.send_replace(MemberState::Gone);
            self.lost.send_replace(true);
            return;
        }
        // Step 5: active, and only then work.
        if let Err(why) = self.activate_as(true).await {
            tracing::error!("this Hub could not become active again and leaves: {why}");
            if let Some(steps) = self.steps.get() {
                (steps.refused)().await;
            }
            self.shown.send_replace(MemberState::Gone);
            self.lost.send_replace(true);
            return;
        }
        tracing::info!(
            node = %self.name,
            "this Hub rejoined: it was the member `{earlier}` and is the member `{now}`"
        );
    }

    /// Ends the member at an orderly stop (C111): `left` as `stopped`
    /// when nothing of it runs, as `stopped_running` when `running` says
    /// that instances or runs go on, or when a run or a deployment that
    /// is not finished still names it. Stops the heartbeat.
    pub async fn leave(&self, running: bool) {
        {
            let mut tasks = locked(&self.tasks);
            self.left.store(true, Ordering::SeqCst);
            for task in tasks.drain(..) {
                task.abort();
            }
        }
        self.shared.stop();
        let Some(hold) = self.hold.lock().await.take() else {
            self.lock.unlock();
            return;
        };
        let id = hold.id().clone();
        let event = self
            .following
            .record_node_event("node.left", id.as_str(), &self.name)
            .await;
        if let Err(e) = event {
            tracing::debug!("the event `node.left` was not recorded: {e}");
        }
        match hold.leave(running).await {
            Ok(true) => {}
            // Ended before, or a run or a deployment that is not finished
            // still names it: the row stays for its successor.
            Ok(false) => tracing::info!(
                "the member `{id}` was not ended at this stop: it was ended before, or work \
                 that is not finished names it. The next start of this node takes over from it"
            ),
            Err(e) => tracing::warn!(
                "the member `{id}` was not ended at this stop: {e}. The next start of this \
                 node takes over from it"
            ),
        }
        self.state.send_replace(MemberState::Left);
        self.lock.unlock();
    }
}

/// The database's time `at` as the time of a heartbeat
/// ([`openseat_deploy::janitor::OwnBeats`]).
fn database_time(at: Millis) -> Duration {
    Duration::from_millis(u64::try_from(at).unwrap_or(0))
}

/// Notes the answer to a heartbeat in the node's row of heartbeats
/// (C125(1), C130(1)). A heartbeat that was accepted counts at the
/// time the database gave it, which its answer carries: the janitor
/// judges the other nodes by that clock, and this node's own clock
/// stands still while a hypervisor holds the node. Any other answer
/// begins the row again. Whether a row that covered `node_timeout`
/// begins again.
fn note_beat(
    beats: &mut openseat_deploy::janitor::OwnBeats,
    answer: &Result<Beaten, StoreError>,
    node_timeout: Duration,
) -> bool {
    let at = match answer {
        Ok(Beaten::Is(_, database_now)) => Some(database_time(*database_now)),
        _ => None,
    };
    beats.answered(at, node_timeout)
}

/// What the janitor asks of the member this process is (C118(1)).
impl openseat_deploy::janitor::MemberView for Membership {
    fn id(&self) -> NodeId {
        Membership::id(self)
    }

    fn beats_on_time(&self, database_now: Millis) -> bool {
        Membership::beats_on_time(self, database_now)
    }

    fn can_work(&self) -> bool {
        Membership::can_work(self)
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.shared.stop();
        for task in locked(&self.tasks).drain(..) {
            task.abort();
        }
    }
}

/// An event of a node, written through a member's handle.
trait NodeEvents {
    fn record_node_event(
        &self,
        kind: &str,
        member: &str,
        node: &str,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
}

impl NodeEvents for HubStore {
    async fn record_node_event(
        &self,
        kind: &str,
        member: &str,
        node: &str,
    ) -> Result<(), StoreError> {
        use openseat_store::repo::EventRepo;
        let mut event = openseat_types::event::Event::new(kind, crate::state::now_ms());
        event.detail = serde_json::json!({ "node": node, "member": member });
        self.insert_events(std::slice::from_ref(&event)).await
    }
}

/// Records an event of a node through a member's handle.
pub(crate) async fn record_node_event(
    store: &HubStore,
    kind: &str,
    member: &str,
    node: &str,
) -> Result<(), StoreError> {
    store.record_node_event(kind, member, node).await
}

/// What a joining node is: its name, its platform, its host's mark, the
/// times of the cluster, and the fingerprints of §6.
struct Join<'a> {
    name: &'a str,
    platform: &'a str,
    mark: &'a HostMark,
    node_timeout: Duration,
    wait: Duration,
    fingerprints: &'a BTreeMap<String, String>,
}

/// Joins as a new member of the node `name`. A start (`start_wait`) waits
/// that long, 35 s for a Hub, for a command's lease and, under the rule
/// "alone", for another member; and 45 s for a fresh row of the name that
/// this host cannot succeed. A rejoin (`None`) waits for a command's
/// lease alone: another member in its place refuses it at once.
async fn join_as(
    store: &HubStore,
    join: &Join<'_>,
    start_wait: Option<Duration>,
) -> Result<(Box<MemberHold>, StartCase), Refusal> {
    let rejoin = start_wait.is_none();
    let start_wait = start_wait.unwrap_or(ALONE_WAIT);
    let started = std::time::Instant::now();
    let mut said = false;
    loop {
        let (waiting, refusal) = match try_join(store, join).await {
            Tried::Held(hold, case) => return Ok((hold, case)),
            Tried::Refused(refusal) => return Err(refusal),
            Tried::Wait(waiting, refusal) => (waiting, refusal),
        };
        let limit = match waiting {
            // A rejoining node finds another member in its place: it
            // leaves at once.
            Waiting::Alone | Waiting::Name if rejoin => Duration::ZERO,
            Waiting::Command | Waiting::Alone => start_wait,
            // A caller that waits for nothing does not wait for a name.
            Waiting::Name => NAME_WAIT.min(start_wait.saturating_mul(2)),
            // A node that rejoins keeps asking while the database is
            // away again: what it runs goes on meanwhile.
            Waiting::Database if rejoin => REJOIN_PATIENCE,
            Waiting::Database => crate::database::STALLED_WAIT,
        };
        if started.elapsed() >= limit {
            return Err(refusal);
        }
        if !said {
            tracing::warn!(
                "{}; waiting up to {} s for it",
                refusal.message,
                limit.as_secs()
            );
            said = true;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// One try: the rows of the name, the case, and the joining transaction.
async fn try_join(store: &HubStore, join: &Join<'_>) -> Tried {
    let unavailable = |e: &StoreError| {
        let refusal = Refusal::new(
            match e {
                StoreError::Unsupported(_) => ErrorCode::StorageDatabaseUnsupported,
                StoreError::HeldElsewhere(_) => ErrorCode::StorageDatabaseInUse,
                _ => ErrorCode::StorageDatabaseUnavailable,
            },
            format!(
                "the node `{}` could not join: {}",
                join.name,
                openseat_store::repo::composed_cause(&e.to_string())
            ),
        );
        if matches!(e, StoreError::Unavailable(_)) && !e.is_lasting() {
            Tried::Wait(Waiting::Database, refusal)
        } else {
            Tried::Refused(refusal)
        }
    };
    let rows = match store.members_named(join.name).await {
        Ok(rows) => rows,
        Err(e) => return unavailable(&e),
    };
    let now = match store.database_now().await {
        Ok(now) => now,
        Err(e) => return unavailable(&e),
    };
    let case = case_of(&rows, join.mark, join.wait, now);
    let rule = JoinRule {
        node_timeout: join.node_timeout,
        alone: ALONE,
        succeeds: match &case {
            StartCase::Succeed(earlier) => Some(earlier.clone()),
            _ => None,
        },
    };
    let member = NewMember {
        id: NodeId::new(),
        name: join.name.to_owned(),
        release: Release {
            text: openseat_types::VERSION.to_owned(),
            serial: openseat_types::release::SERIAL,
        },
        platform: join.platform.to_owned(),
        // What must be alike between the nodes, and what is only shown
        // (piece 5.2b3).
        fingerprints: join.fingerprints.clone(),
        host: join.mark.clone(),
        proof: random_proof(),
    };
    let refused = match store.hold_member(&member, &rule).await {
        Ok(HeldMember::Held(hold)) => return Tried::Held(hold, case),
        Ok(HeldMember::Refused(refused)) => refused,
        Err(e) => return unavailable(&e),
    };
    let described = |member: &Member| {
        format!(
            "the node `{}` (hub pid {}, member {})",
            member.name, member.host.pid, member.id
        )
    };
    match refused {
        JoinRefused::CommandHolds(holder) => Tried::Wait(
            Waiting::Command,
            Refusal::new(
                ErrorCode::StorageDatabaseInUse,
                format!(
                    "the database is in use by a command: the `hub` lease is held by `{holder}`. \
                     Start the Hub again once the command has ended"
                ),
            ),
        ),
        // The rows changed between the read and the join: read again.
        JoinRefused::Changed => Tried::Wait(
            Waiting::Database,
            Refusal::new(
                ErrorCode::StorageDatabaseUnavailable,
                format!(
                    "the rows of the node `{}` changed while it joined",
                    join.name
                ),
            ),
        ),
        // Under the rule "alone" a member that keeps this one out is the
        // other Hub of 5.1, whatever its name: 35 s, then the same code.
        JoinRefused::NameHeld(member, _) if ALONE => Tried::Wait(
            Waiting::Alone,
            Refusal::new(
                ErrorCode::StorageDatabaseInUse,
                format!(
                    "the database is in use by {}: another Hub uses this database. Stop the \
                     other Hub, or wait until its heartbeat has stopped for {} s",
                    described(&member),
                    join.node_timeout.as_secs()
                ),
            ),
        ),
        JoinRefused::NameHeld(member, _) => Tried::Wait(
            Waiting::Name,
            Refusal::new(
                ErrorCode::NodeNameTaken,
                format!(
                    "the name `{}` is taken by {}, which sends heartbeats and is not the \
                     earlier process of this node on this host: a name belongs to one host. \
                     Give this node another node.name, or stop the other Hub",
                    join.name,
                    described(&member)
                ),
            ),
        ),
        JoinRefused::NotAlone(member) => Tried::Wait(
            Waiting::Alone,
            Refusal::new(
                ErrorCode::StorageDatabaseInUse,
                format!(
                    "the database is in use by {}: this release serves a database with one \
                     node. Stop the other Hub, or wait until its heartbeat has stopped for {} s",
                    described(&member),
                    join.node_timeout.as_secs()
                ),
            ),
        ),
        JoinRefused::Behind { serial } => Tried::Refused(Refusal::new(
            ErrorCode::NodeMismatch,
            format!(
                "a member of the cluster runs a release more than one behind this one (its \
                 serial is {serial}, this one's is {}): upgrade the nodes one release at a time",
                openseat_types::release::SERIAL
            ),
        )),
        JoinRefused::Ahead { serial } => Tried::Refused(Refusal::new(
            ErrorCode::NodeMismatch,
            format!(
                "a member of the cluster runs a release more than one ahead of this one (its \
                 serial is {serial}, this one's is {}): install a newer release on this node",
                openseat_types::release::SERIAL
            ),
        )),
    }
}

/// A random value for the member's file on the shared directory (C104).
fn random_proof() -> String {
    let mut bytes = [0u8; 16];
    let read = std::fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
    if read.is_err() {
        return NodeId::new().as_str().to_owned();
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ---------------------------------------------------------------------
// The likeness of the nodes (stage 5, piece 5.2b3; §6 of the plan).

/// The items of §6 that must be the same on every node of a cluster
/// (C12, C87): the keys, the platform, the data directory's path, the
/// id ranges, the addresses, the cluster's times, and the kind of the
/// shared file system. A name that is not here is only reported.
const REQUIRED: [&str; 9] = [
    "signing key",
    "platform",
    "data directory",
    "id range",
    "domains",
    "content mode",
    "node timeout",
    "run grace",
    "file system",
];

/// The item that names the release a member runs: two members of
/// different releases are compared in the items both know.
const RELEASE: &str = "release";

/// Whether the item with this name must be the same on every node of a
/// cluster. Each secret key and each backend has an item of its own.
pub fn required(item: &str) -> bool {
    REQUIRED.contains(&item) || item.starts_with("secret key ") || item.starts_with("backend ")
}

/// The fingerprints of the items of §6: a hash of the value of each
/// item, and for a key a hash of the key with a label of its own, so
/// that the fingerprint cannot be used to test guesses of anything but
/// that key.
///
/// The items that must be the same on every node are here beside the
/// ones that are only reported; [`required`] says which is which.
pub fn fingerprints(
    config: &HubConfig,
    keys: &Keys,
    mount: &MountFacts,
) -> BTreeMap<String, String> {
    fingerprints_of(config, keys, mount, &crate::api::admin::platform_text())
}

/// [`fingerprints`] with the platform given, so that a test may
/// compare two nodes of another platform.
fn fingerprints_of(
    config: &HubConfig,
    keys: &Keys,
    mount: &MountFacts,
    platform: &str,
) -> BTreeMap<String, String> {
    let mut out = keys.fingerprints();
    out.insert("platform".to_owned(), digest_of(platform));
    out.insert(
        "data directory".to_owned(),
        digest(&[config
            .server
            .data_dir
            .as_os_str()
            .as_encoded_bytes()
            .to_vec()]),
    );
    for backend in &config.backends {
        let mut parts = vec![backend.name.clone(), backend.kind.as_str().to_owned()];
        parts.extend(subordinate_ranges(backend));
        out.insert(
            format!("backend {}", backend.name),
            digest(&[parts.join("\n").into_bytes()]),
        );
    }
    let [first, last] = config.isolation.uid_range;
    out.insert("id range".to_owned(), digest_of(&format!("{first}-{last}")));
    out.insert(
        "domains".to_owned(),
        digest_of(&format!(
            "{}\n{}",
            config.content.domain.as_deref().unwrap_or(""),
            config.content.host.as_deref().unwrap_or("")
        )),
    );
    out.insert(
        "content mode".to_owned(),
        digest_of(content_mode(config.content.mode)),
    );
    out.insert(
        "node timeout".to_owned(),
        digest_of(&config.cluster.node_timeout.as_millis().to_string()),
    );
    out.insert(
        "run grace".to_owned(),
        digest_of(&config.cluster.run_grace.as_millis().to_string()),
    );
    out.insert("file system".to_owned(), digest_of(&file_system(mount)));
    // Reported and not enforced: the interpreters and the tools with
    // their paths; the image ids of `podman`; the release; the mount's
    // options; whether each backend can set a deadline; and the rest of
    // the configuration.
    out.insert(
        "interpreters".to_owned(),
        digest_of(&interpreters_of(config)),
    );
    out.insert("tools".to_owned(), digest_of(&tools_of(config)));
    out.insert("images".to_owned(), digest_of(&images_of(config)));
    out.insert("release".to_owned(), digest_of(openseat_types::VERSION));
    out.insert(
        "mount options".to_owned(),
        digest_of(&mount.options.join("\n")),
    );
    out.insert("deadlines".to_owned(), digest_of(&deadlines_of(config)));
    out.insert(
        "configuration".to_owned(),
        digest_of(&rest_of_configuration(config)),
    );
    out
}

/// The subordinate id ranges of a backend: the ranges of the ids its
/// containers run under. The helper's range is the item `id range`.
fn subordinate_ranges(backend: &BackendConfig) -> Vec<String> {
    let Some(podman) = backend.podman_settings() else {
        return Vec::new();
    };
    let (first, last) = podman.space_uids;
    let (build_first, build_last) = podman.build_uids;
    vec![
        format!("spaces {first}-{last}"),
        format!("builds {build_first}-{build_last}"),
    ]
}

/// The interpreters with their paths: they may differ between the
/// nodes, and the difference is shown.
fn interpreters_of(config: &HubConfig) -> String {
    let mut parts: Vec<String> = Vec::new();
    for interpreter in &config.interpreters.python {
        parts.push(format!(
            "python {} {}",
            interpreter.version,
            interpreter.path.display()
        ));
    }
    for interpreter in &config.interpreters.r {
        parts.push(format!(
            "r {} {}",
            interpreter.version,
            interpreter.path.display()
        ));
    }
    parts.join("\n")
}

/// The tools with their paths.
fn tools_of(config: &HubConfig) -> String {
    let mut parts = vec![
        format!("uv {}", config.tools.uv.display()),
        format!("renv {}", config.tools.renv_version),
    ];
    for tool in &config.tools.installed {
        parts.push(format!(
            "{} {} {}",
            tool.name,
            tool.version,
            tool.path.display()
        ));
    }
    parts.join("\n")
}

/// The images of the backends that run content in images, by name and
/// reference: the ids they are found under.
fn images_of(config: &HubConfig) -> String {
    config
        .images
        .iter()
        .map(|image| format!("{} {}", image.name, image.reference))
        .collect::<Vec<String>>()
        .join("\n")
}

/// Whether each backend can set a deadline for a run (§4): the helper
/// arms a timer, `podman` reads a deadline file, and a plain process of
/// the Hub's own user cannot.
fn deadlines_of(config: &HubConfig) -> String {
    config
        .backends
        .iter()
        .map(|backend| {
            format!(
                "{} {}",
                backend.name,
                if backend.kind.can_set_deadline() {
                    "yes"
                } else {
                    "no"
                }
            )
        })
        .collect::<Vec<String>>()
        .join("\n")
}

/// The kind of the shared file system, and the major version of NFS.
fn file_system(mount: &MountFacts) -> String {
    let kind = match mount.kind {
        Kind::Local => "local",
        Kind::Nfs => "nfs",
        Kind::GlusterFs => "glusterfs",
        Kind::OtherNetwork => "other network",
    };
    let major = match mount.nfs_major {
        Some(major) => major.to_string(),
        None => "none".to_owned(),
    };
    format!("{kind} {major}")
}

/// The content mode, as the configuration writes it.
fn content_mode(mode: ContentMode) -> &'static str {
    match mode {
        ContentMode::Subdomain => "subdomain",
        ContentMode::SameOrigin => "same-origin",
        ContentMode::Host => "host",
    }
}

/// The rest of the configuration: the parts of it that say how the
/// installation behaves. The node's own settings, and the items that
/// have a fingerprint of their own, are left out.
fn rest_of_configuration(config: &HubConfig) -> String {
    let parts = vec![
        part("access", &config.access, &[]),
        part("auth", &config.auth, &[]),
        part("builds", &config.builds, &[]),
        part("content", &config.content, &["mode", "domain", "host"]),
        part("content_types", &config.content_types, &[]),
        part(
            "database",
            &config.database,
            &[
                "password_file",
                "tls_ca_file",
                "tls_client_cert",
                "tls_client_key",
            ],
        ),
        part("defaults", &config.defaults, &[]),
        part("dispatch", &config.dispatch, &[]),
        part("email", &config.email, &[]),
        part("extensions", &config.extensions, &[]),
        part("integrations", &config.integrations, &[]),
        part("isolation", &config.isolation, &["uid_range"]),
        part("limits", &config.limits, &[]),
        part("repositories", &config.repositories, &[]),
        part("retention", &config.retention, &[]),
        part("safeguards", &config.safeguards, &[]),
        part(
            "server",
            &config.server,
            &[
                "listen",
                "tls_cert",
                "tls_key",
                "trusted_proxies",
                "outbound_proxy",
                "data_dir",
                "keys_dir",
            ],
        ),
        part("sources", &config.sources, &[]),
        part("telemetry", &config.telemetry, &[]),
        part("cluster", &config.cluster, &["node_timeout", "run_grace"]),
    ];
    serde_json::to_string(&parts).unwrap_or_default()
}

/// One part of the configuration as a JSON value, without the keys that
/// are the node's own or that have an item of their own.
fn part<T: serde::Serialize>(
    name: &str,
    value: &T,
    without: &[&str],
) -> (String, serde_json::Value) {
    let mut value = serde_json::to_value(value).unwrap_or(serde_json::Value::Null);
    if let Some(object) = value.as_object_mut() {
        for key in without {
            object.remove(*key);
        }
    }
    (name.to_owned(), value)
}

/// A hash of some parts: SHA-256 over the parts, each with its length,
/// so that two different sets of parts cannot give the same hash.
fn digest(parts: &[Vec<u8>]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A hash of a text.
fn digest_of(text: &str) -> String {
    digest(&[text.as_bytes().to_vec()])
}

/// The mount of the data directory, read in a guarded thread: a data
/// directory that does not answer must not hold the start (C74, C103).
async fn mount_of(shared: &crate::shared::Shared, layout: &Layout) -> Result<MountFacts, Refusal> {
    let path = layout.data_dir().to_owned();
    match shared.call(move || crate::mounts::of(&path)).await {
        Ok(Some(facts)) => Ok(facts),
        Ok(None) => Err(Refusal::new(
            ErrorCode::NodeFilesystem,
            format!(
                "the system's mount table names no mount for the data directory {}",
                layout.data_dir().display()
            ),
        )),
        Err(_) => Err(Refusal::new(
            ErrorCode::NodeFilesystem,
            format!(
                "the data directory {} did not answer: the mount of the data directory could \
                 not be read",
                layout.data_dir().display()
            ),
        )),
    }
}

/// One item in which two members' fingerprints differ.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    /// The item's name, as the fingerprint map's key.
    pub item: String,
    /// Whether the item must be the same on every node of a cluster.
    pub required: bool,
}

impl Difference {
    /// The line that names the difference: for `openseat admin nodes`,
    /// for `check`, and for the log of the node that differs.
    pub fn text(&self, other: &str) -> String {
        if self.required {
            format!(
                "the item `{}` differs from the node `{}`'s: every node of a cluster must \
                 have the same",
                self.item, other
            )
        } else {
            format!(
                "the item `{}` differs from the node `{}`'s",
                self.item, other
            )
        }
    }
}

/// The refusal of a node that does not match the cluster: the item
/// that differs is named.
fn mismatch_refusal(difference: &Difference, other: &Member) -> Refusal {
    Refusal::new(
        ErrorCode::NodeMismatch,
        format!(
            "this node does not match the cluster: the item `{}` differs from the node `{}`'s. \
             The item must be the same on every node of a cluster. Correct this node's \
             configuration, or give this node a data directory and a name of its own",
            difference.item, other.name
        ),
    )
}

/// The items in which two members' fingerprints differ, in the order of
/// the names. A member with no fingerprints has nothing to compare: it
/// was joined by a release that did not record them.
///
/// Two members of the same release are compared in every item. Two
/// members of different releases are compared in the items both know: a
/// release that is one older does not know every item, and a cluster is
/// upgraded one node at a time (C13).
pub fn differences(
    ours: &BTreeMap<String, String>,
    theirs: &BTreeMap<String, String>,
) -> Vec<Difference> {
    if ours.is_empty() || theirs.is_empty() {
        return Vec::new();
    }
    let same_release = ours.get(RELEASE) == theirs.get(RELEASE);
    let mut names: Vec<&String> = ours.keys().chain(theirs.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|name| same_release || (ours.contains_key(*name) && theirs.contains_key(*name)))
        .filter(|name| ours.get(*name) != theirs.get(*name))
        .map(|name| Difference {
            item: name.clone(),
            required: required(name),
        })
        .collect()
}

/// The member whose values are the cluster's: the active member that has
/// been one longest. A member that is still joining has taken that place
/// when no member is active yet, and its values are the cluster's.
pub fn reference<'a>(
    rows: &'a [(Member, Option<Beat>)],
    me: Option<&NodeId>,
) -> Option<&'a Member> {
    let others: Vec<&Member> = rows
        .iter()
        .map(|(member, _)| member)
        .filter(|member| !member.state.is_ended() && me.is_none_or(|me| member.id != *me))
        .collect();
    others
        .iter()
        .copied()
        .filter(|member| member.state == MemberState::Active)
        .min_by_key(|member| member.created_at)
        .or_else(|| others.into_iter().min_by_key(|member| member.created_at))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [C130(1)] The row of the node's own heartbeats is timed by the
    /// database: each accepted heartbeat counts at the time its answer
    /// carries. Two guests that their hypervisor pauses wake with clocks
    /// that stood still; the database's time of the next heartbeat is
    /// later by the whole pause, so the row begins again and does not
    /// cover the node timeout. An answer that is not an accepted
    /// heartbeat begins the row again as well.
    #[test]
    fn the_node_s_heartbeats_are_timed_by_the_database_s_clock() {
        use openseat_deploy::janitor::OwnBeats;
        let timeout = Duration::from_secs(30);
        let at = |s: i64| 1_700_000_000_000 + 1000 * s;
        let beat = |s: i64| Ok(Beaten::Is(MemberState::Active, at(s)));
        let mut beats = OwnBeats::default();
        for s in (0..=30).step_by(5) {
            assert!(!note_beat(&mut beats, &beat(s), timeout));
        }
        assert!(beats.cover(database_time(at(31)), timeout));
        // Paused for 100 s: the next heartbeat is sent five seconds
        // after the last one by the node's clock, and the database
        // writes it 105 s after the last one.
        assert!(!beats.cover(database_time(at(135)), timeout));
        assert!(note_beat(&mut beats, &beat(135), timeout), "not told");
        assert!(!beats.cover(database_time(at(135)), timeout));
        for s in (140..=165).step_by(5) {
            assert!(!note_beat(&mut beats, &beat(s), timeout));
        }
        assert!(beats.cover(database_time(at(165)), timeout));
        // The member is gone, or the database did not answer.
        assert!(note_beat(&mut beats, &Ok(Beaten::Gone), timeout));
        assert!(!beats.cover(database_time(at(165)), timeout));
        let refused = Err(StoreError::Unavailable("a test".to_owned()));
        assert!(!note_beat(&mut beats, &refused, timeout));
    }

    /// [C120(2), L2] A member that cannot become active does not ask for
    /// ever: after `REJOIN_PATIENCE` the wait ends with a message that
    /// says what it waited for. Here the database goes away between the
    /// join and the activation.
    #[tokio::test]
    async fn a_member_that_cannot_become_active_gives_up_and_says_what_it_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let config = HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
            dir.path().display()
        ))
        .unwrap();
        let store: HubStore =
            openseat_store::sqlite::SqliteStore::open(&dir.path().join("hub.db"), 0)
                .await
                .unwrap()
                .into();
        let lock = RuntimeLock::take_at(&dir.path().join("run").join(LOCK_FILE))
            .map_err(|refused| refused.message())
            .unwrap();
        let membership = Membership::join(
            &store,
            &config,
            Facts {
                name: "local".to_owned(),
                platform: "test".to_owned(),
                lock,
                wait: Duration::ZERO,
                layout: Layout::new(dir.path(), dir.path().join("run")),
            },
        )
        .await
        .unwrap();
        store.close().await;
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let refused = tokio::time::timeout(REJOIN_PATIENCE * 3, membership.activate())
            .await
            .expect("the wait for the activation has no bound")
            .expect_err("a closed store made the member active");
        let waited = started.elapsed();
        assert!(waited >= REJOIN_PATIENCE, "{waited:?}");
        assert!(
            waited < REJOIN_PATIENCE + Duration::from_secs(60),
            "{waited:?}"
        );
        assert!(
            refused.contains("did not become active within 3600 s"),
            "{refused}"
        );
        assert!(refused.contains("it waited for the database"), "{refused}");
        assert!(
            refused.contains("storage.database_unavailable"),
            "{refused}"
        );
    }

    fn mark() -> HostMark {
        HostMark {
            boot_id: "boot-a".into(),
            lock_dev: 40,
            lock_ino: 7,
            pid: 100,
            process_started: 5,
        }
    }

    fn row(id: &str, host: HostMark) -> Member {
        Member {
            id: NodeId(id.into()),
            name: "n".into(),
            release: Release {
                text: "1".into(),
                serial: 1,
            },
            platform: "p".into(),
            fingerprints: BTreeMap::new(),
            host,
            proof: "x".into(),
            seen_by: None,
            state: MemberState::Active,
            created_at: 1_000,
            ended_at: None,
            ended_why: None,
            last_beat_at: None,
            cleaned_at: None,
            drain_deadline: None,
        }
    }

    fn ended(mut member: Member, state: MemberState, why: EndedWhy, at: Millis) -> Member {
        member.state = state;
        member.ended_why = Some(why);
        member.ended_at = Some(at);
        member.last_beat_at = Some(at);
        member
    }

    const WAIT: Duration = Duration::from_secs(340);
    const NOW: Millis = 10_000_000;

    fn case(rows: &[Member]) -> StartCase {
        let rows: Vec<(Member, Option<Beat>)> =
            rows.iter().map(|member| (member.clone(), None)).collect();
        case_of(&rows, &mark(), WAIT, NOW)
    }

    /// [5.2a2] `case_of`, row by row of §2's table.
    #[test]
    fn no_row_and_rows_that_ended_in_order_are_a_new_start() {
        assert_eq!(case(&[]), StartCase::New);
        let stopped = ended(row("a", mark()), MemberState::Left, EndedWhy::Stopped, NOW);
        let succeeded = ended(
            row("b", mark()),
            MemberState::Gone,
            EndedWhy::Succeeded,
            NOW,
        );
        assert_eq!(case(&[stopped, succeeded]), StartCase::New);
    }

    #[test]
    fn row_one_a_row_that_is_not_ended_with_the_proof_is_succeeded() {
        for state in [
            MemberState::Joining,
            MemberState::Active,
            MemberState::Draining,
        ] {
            let mut member = row("a", mark());
            member.state = state;
            assert_eq!(case(&[member]), StartCase::Succeed(NodeId("a".into())));
        }
        // Left with work running, and not cleaned yet.
        let mut left = ended(
            row("a", mark()),
            MemberState::Left,
            EndedWhy::StoppedRunning,
            NOW,
        );
        assert_eq!(
            case(std::slice::from_ref(&left)),
            StartCase::Succeed(NodeId("a".into()))
        );
        // Long ago too: the wait is not asked of a row that is succeeded.
        left.last_beat_at = Some(0);
        assert_eq!(case(&[left]), StartCase::Succeed(NodeId("a".into())));
    }

    #[test]
    fn the_proof_needs_this_boot_and_the_lock_files_own_numbers() {
        let other_boot = HostMark {
            boot_id: "boot-b".into(),
            ..mark()
        };
        let other_dev = HostMark {
            lock_dev: 41,
            ..mark()
        };
        let other_ino = HostMark {
            lock_ino: 8,
            ..mark()
        };
        for host in [other_boot, other_dev, other_ino] {
            // Row four: not ended, and no proof.
            assert_eq!(
                case(&[row("a", host.clone())]),
                StartCase::WaitThenJoin(NodeId("a".into())),
                "{host:?}"
            );
            // Left with work running, without the proof: nothing to
            // succeed, nothing to take back.
            let left = ended(
                row("a", host.clone()),
                MemberState::Left,
                EndedWhy::StoppedRunning,
                NOW,
            );
            assert_eq!(case(&[left]), StartCase::New, "{host:?}");
            let silent = ended(row("a", host), MemberState::Gone, EndedWhy::Silent, NOW);
            assert_eq!(case(&[silent]), StartCase::New);
        }
        // A host that could not read its boot identifier proves nothing.
        let unknown = HostMark {
            boot_id: String::new(),
            ..mark()
        };
        let rows = vec![(row("a", unknown.clone()), None)];
        assert_eq!(
            case_of(&rows, &unknown, WAIT, NOW),
            StartCase::WaitThenJoin(NodeId("a".into()))
        );
    }

    #[test]
    fn a_process_number_changes_no_answer() {
        // A number that no process has, and this process's own.
        for pid in [u32::MAX - 1, std::process::id(), 1] {
            for started in [0, 5, u64::MAX] {
                let host = HostMark {
                    pid,
                    process_started: started,
                    ..mark()
                };
                assert_eq!(
                    case(&[row("a", host.clone())]),
                    StartCase::Succeed(NodeId("a".into()))
                );
                let unproven = HostMark {
                    lock_ino: 99,
                    ..host
                };
                assert_eq!(
                    case(&[row("a", unproven)]),
                    StartCase::WaitThenJoin(NodeId("a".into()))
                );
            }
        }
    }

    #[test]
    fn row_three_rows_that_went_silent_within_the_wait_are_taken_back() {
        let wait = Millis::try_from(WAIT.as_millis()).unwrap();
        let within = ended(
            row("a", mark()),
            MemberState::Gone,
            EndedWhy::Silent,
            NOW - wait,
        );
        assert_eq!(
            case(std::slice::from_ref(&within)),
            StartCase::TakeBack(vec![NodeId("a".into())])
        );
        let older = ended(
            row("b", mark()),
            MemberState::Gone,
            EndedWhy::Silent,
            NOW - wait - 1,
        );
        assert_eq!(case(std::slice::from_ref(&older)), StartCase::New);
        // Left with work running and cleaned by the janitor since.
        let mut cleaned = ended(
            row("c", mark()),
            MemberState::Left,
            EndedWhy::StoppedRunning,
            NOW - 5,
        );
        cleaned.cleaned_at = Some(NOW - 1);
        cleaned.created_at = 500;
        // Several rows are treated one by one, the oldest first.
        assert_eq!(
            case(&[within.clone(), older, cleaned.clone()]),
            StartCase::TakeBack(vec![NodeId("c".into()), NodeId("a".into())])
        );
        // A row that is not ended comes first: it is succeeded.
        assert_eq!(
            case(&[within, row("d", mark())]),
            StartCase::Succeed(NodeId("d".into()))
        );
    }

    #[test]
    fn the_wait_of_a_run_grace_is_as_the_plan_counts_it() {
        assert_eq!(
            wait_of(Duration::from_secs(300)),
            Duration::from_secs(340),
            "five minutes, ten seconds, and a margin of thirty"
        );
        assert_eq!(
            wait_of(Duration::from_secs(1200)),
            Duration::from_secs(1330)
        );
    }

    /// A Hub built in a process after another Hub of that process: it
    /// is refused while the earlier one has not stopped, and takes the
    /// lock over once it has, although the earlier Hub's values still
    /// exist. What the earlier Hub does with its lock afterwards changes
    /// nothing for the later one.
    #[test]
    fn a_later_hub_of_the_process_takes_the_lock_over_from_one_that_stopped() {
        let dir = std::env::temp_dir().join(format!(
            "openseat-member-lock-{}-{}",
            std::process::id(),
            NodeId::new()
        ));
        let path = dir.join("run").join(LOCK_FILE);
        let first = RuntimeLock::take_at(&path).unwrap();
        first.note(Some(&NodeId("member-1".into())));
        let stopped = Arc::new(AtomicBool::new(false));
        // Nothing says yet when the first has stopped: refused.
        assert!(RuntimeLock::take_at(&path).is_err());
        first.over_when({
            let stopped = Arc::clone(&stopped);
            move || stopped.load(Ordering::SeqCst)
        });
        assert!(
            RuntimeLock::take_at(&path).is_err(),
            "the first has not stopped"
        );
        stopped.store(true, Ordering::SeqCst);
        let second = RuntimeLock::take_at(&path).expect("the lock is taken over");
        assert_eq!(second.numbers(), first.numbers());
        second.note(Some(&NodeId("member-2".into())));
        // The first is still there, and can do nothing to the lock.
        first.note(Some(&NodeId("member-1".into())));
        first.unlock();
        assert_eq!(
            lock_holder(&path),
            Some((Some("member-2".into()), Some(std::process::id())))
        );
        // The second has not stopped: a third is refused, as is a
        // process that opens the file anew.
        assert!(RuntimeLock::take_at(&path).is_err());
        drop(first);
        assert!(RuntimeLock::take_at(&path).is_err());
        // Given up by the one that holds it, the lock is free.
        second.unlock();
        let third = RuntimeLock::take_at(&path).unwrap();
        assert_eq!(third.numbers(), second.numbers());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lock_is_one_process_s_and_keeps_its_numbers() {
        let dir = std::env::temp_dir().join(format!(
            "openseat-member-lock-{}-{}",
            std::process::id(),
            NodeId::new()
        ));
        let path = dir.join("run").join(LOCK_FILE);
        let lock = RuntimeLock::take_at(&path).unwrap();
        let numbers = lock.numbers();
        lock.note(Some(&NodeId("member-1".into())));
        // A second taker in the same process has another open file: it
        // is refused, and reads who holds the lock.
        match RuntimeLock::take_at(&path) {
            Err(LockRefused::Held { id, pid, .. }) => {
                assert_eq!(id.as_deref(), Some("member-1"));
                assert_eq!(pid, Some(std::process::id()));
            }
            _ => panic!("the lock was taken twice"),
        }
        // Reading the holder takes no lock (C112).
        assert_eq!(
            lock_holder(&path),
            Some((Some("member-1".into()), Some(std::process::id())))
        );
        let again = RuntimeLock::take_at(&path);
        assert!(again.is_err(), "reading the holder disturbed the lock");
        drop(lock);
        // The file is never removed: the next holder finds the numbers.
        let next = RuntimeLock::take_at(&path).unwrap();
        assert_eq!(next.numbers(), numbers);
        let mark = host_mark(&next);
        assert_eq!((mark.lock_dev, mark.lock_ino), numbers);
        assert_eq!(mark.pid, std::process::id());
        assert!(!mark.boot_id.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_child_does_not_inherit_the_lock() {
        let dir = std::env::temp_dir().join(format!(
            "openseat-member-child-{}-{}",
            std::process::id(),
            NodeId::new()
        ));
        let path = dir.join(LOCK_FILE);
        let lock = RuntimeLock::take_at(&path).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        drop(lock);
        // The child lives on; were the file open in it, the lock would
        // still be held.
        // Another test's child may be between its fork and its exec at
        // this moment, with every file of this process still open in it:
        // such a child holds the lock for an instant, so the take is
        // tried for a while.
        let mut again = RuntimeLock::take_at(&path);
        for _ in 0..100 {
            if again.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            again = RuntimeLock::take_at(&path);
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(again.is_ok(), "a child held the lock");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A configuration for the tests of §6: a node of a cluster, with
    /// the keys in a directory of its own.
    fn config_of(dir: &Path, extra: &str) -> HubConfig {
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [database]\nkind = \"postgres\"\nhost = \"localhost\"\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{extra}",
            dir.display()
        ))
        .unwrap()
    }

    /// The mount of a shared directory of the tests.
    fn mount() -> MountFacts {
        MountFacts {
            point: PathBuf::from("/srv/data"),
            kind: Kind::Nfs,
            fs_type: "nfs4".to_owned(),
            nfs_major: Some(4),
            options: vec!["rw".to_owned(), "vers=4.2".to_owned()],
        }
    }

    /// The fingerprints of a configuration with the given keys.
    fn prints_of(config: &HubConfig) -> BTreeMap<String, String> {
        let keys = openseat_secrets::Keys::load_or_create(&config.server.keys_dir).unwrap();
        fingerprints(config, &keys, &mount())
    }

    /// [5.2b3] Every item of §6 is fingerprinted: the ones that must be
    /// the same on every node, and the ones that are only reported.
    #[test]
    fn every_item_of_the_plan_is_fingerprinted() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_of(dir.path(), "");
        let prints = prints_of(&config);
        for item in [
            "signing key",
            "secret key 1",
            "platform",
            "data directory",
            "id range",
            "domains",
            "content mode",
            "node timeout",
            "run grace",
            "file system",
            "backend testing",
        ] {
            assert!(prints.contains_key(item), "{item} is not fingerprinted");
        }
        for item in [
            "interpreters",
            "tools",
            "images",
            "release",
            "mount options",
            "deadlines",
            "configuration",
        ] {
            assert!(prints.contains_key(item), "{item} is not fingerprinted");
        }
        // The items that must be the same are the ones §6 names, and the
        // ones that are only reported are the rest.
        for item in [
            "signing key",
            "secret key 1",
            "platform",
            "data directory",
            "id range",
            "domains",
            "content mode",
            "node timeout",
            "run grace",
            "file system",
            "backend testing",
        ] {
            assert!(required(item), "{item} must be the same on every node");
        }
        for item in [
            "interpreters",
            "tools",
            "images",
            "release",
            "mount options",
            "deadlines",
            "configuration",
        ] {
            assert!(!required(item), "{item} is only reported");
        }
    }

    /// [5.2b3] Two nodes that differ in one item are told apart in that
    /// item alone, and the item that must be the same is told from the
    /// one that is only reported.
    #[test]
    fn two_nodes_are_told_apart_in_the_items_that_differ() {
        let dir = tempfile::tempdir().unwrap();
        let one = config_of(dir.path(), "");
        let two = config_of(dir.path(), "[cluster]\nrun_grace = \"7m\"\n");
        let prints = prints_of(&one);
        let other = prints_of(&two);
        let found = differences(&prints, &other);
        let items: Vec<&str> = found
            .iter()
            .map(|difference| difference.item.as_str())
            .collect();
        assert_eq!(items, vec!["run grace"], "{items:?}");
        assert!(found[0].required, "the run grace must be the same");
        // The other way round is the same.
        assert_eq!(
            differences(&other, &prints)
                .iter()
                .map(|difference| difference.item.as_str())
                .collect::<Vec<&str>>(),
            vec!["run grace"]
        );
    }

    /// [5.2b3] A difference in an item that is only reported is shown
    /// and does not keep a node from joining.
    #[test]
    fn a_difference_in_the_rest_of_the_configuration_is_only_reported() {
        let dir = tempfile::tempdir().unwrap();
        let one = config_of(dir.path(), "");
        let two = config_of(dir.path(), "[limits]\nmax_instances = 3\n");
        let prints = prints_of(&one);
        let other = prints_of(&two);
        let found = differences(&prints, &other);
        let items: Vec<&str> = found
            .iter()
            .map(|difference| difference.item.as_str())
            .collect();
        assert_eq!(items, vec!["configuration"], "{items:?}");
        assert!(
            !found[0].required,
            "the rest of the configuration is only reported"
        );
    }

    /// [5.2b3] Two members of different releases are compared in the
    /// items both know: a cluster is upgraded one node at a time, and a
    /// release that is one older does not know every item (C13).
    #[test]
    fn two_members_of_different_releases_are_compared_in_the_items_both_know() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_of(dir.path(), "");
        let prints = prints_of(&config);
        let mut older = prints.clone();
        older.insert("an item of a newer release".to_owned(), "x".to_owned());
        older.insert(RELEASE.to_owned(), "0.1.0".to_owned());
        let mut newer = prints.clone();
        newer.insert(RELEASE.to_owned(), "0.2.0".to_owned());
        // The item the older release does not know is not compared: the
        // difference that is found is the release, which is only
        // reported.
        let found = differences(&older, &newer);
        let items: Vec<&str> = found
            .iter()
            .map(|difference| difference.item.as_str())
            .collect();
        assert_eq!(items, vec![RELEASE], "{items:?}");
        assert!(!found[0].required, "the release is only reported");
        // Two members of the same release are compared in every item.
        assert!(differences(&prints, &prints).is_empty());
    }

    /// [5.2b3] Two nodes of another platform are told apart in the
    /// platform, and the platform must be the same on every node.
    #[test]
    fn two_nodes_of_another_platform_are_told_apart_in_the_platform() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_of(dir.path(), "");
        let keys = openseat_secrets::Keys::load_or_create(&config.server.keys_dir).unwrap();
        let one = fingerprints_of(&config, &keys, &mount(), "ubuntu 24.04 x86_64");
        let other = fingerprints_of(&config, &keys, &mount(), "debian 12 x86_64");
        let found = differences(&one, &other);
        let items: Vec<&str> = found
            .iter()
            .map(|difference| difference.item.as_str())
            .collect();
        assert_eq!(items, vec!["platform"], "{items:?}");
        assert!(found[0].required, "the platform must be the same");
    }

    /// [5.2b3] Two nodes with another image id are told apart in the
    /// images, and the images are only reported: a node may have an
    /// image of its own.
    #[test]
    fn two_nodes_with_another_image_are_told_apart_in_the_images() {
        let dir = tempfile::tempdir().unwrap();
        let one = config_of(dir.path(), "");
        let two = config_of(
            dir.path(),
            "[[images]]\nname = \"base\"\nreference = \"base:2\"\n",
        );
        let prints = prints_of(&one);
        let other = prints_of(&two);
        let found = differences(&prints, &other);
        let items: Vec<&str> = found
            .iter()
            .map(|difference| difference.item.as_str())
            .collect();
        assert_eq!(items, vec!["images"], "{items:?}");
        assert!(!found[0].required, "the images are only reported");
    }

    /// [5.2b3] The fingerprint of a key tests that key alone: two keys
    /// of the same bytes have different fingerprints, because each key
    /// has a label of its own.
    #[test]
    fn a_fingerprint_of_a_key_tests_that_key_alone() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let keys_dir = dir.path().join("keys");
        std::fs::create_dir_all(&keys_dir).unwrap();
        let mut permissions = std::fs::metadata(&keys_dir).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&keys_dir, permissions).unwrap();
        let same = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        for name in ["secret-1.key", "signing.key"] {
            let path = keys_dir.join(name);
            std::fs::write(&path, format!("{same}\n")).unwrap();
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o600);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        let keys = openseat_secrets::Keys::load(&keys_dir).unwrap();
        let prints = keys.fingerprints();
        assert_eq!(prints.len(), 2, "{prints:?}");
        assert_ne!(prints["secret key 1"], prints["signing key"]);
    }

    /// [5.2b3] The member whose values are the cluster's is the active
    /// member that has been one longest.
    #[test]
    fn the_oldest_active_member_is_what_the_cluster_must_match() {
        let member_row = |id: &str, state: MemberState, created_at: Millis| {
            let mut member = row(id, mark());
            member.state = state;
            member.created_at = created_at;
            member
        };
        let rows = vec![
            (member_row("a", MemberState::Active, 300), None),
            (member_row("b", MemberState::Active, 100), None),
            (member_row("c", MemberState::Joining, 50), None),
            (member_row("d", MemberState::Gone, 10), None),
        ];
        assert_eq!(
            reference(&rows, None).map(|member| member.id.as_str()),
            Some("b")
        );
        // A member that is still joining has that place when no member
        // is active: its values are the cluster's.
        let rows = vec![
            (member_row("c", MemberState::Joining, 50), None),
            (member_row("d", MemberState::Gone, 10), None),
        ];
        assert_eq!(
            reference(&rows, None).map(|member| member.id.as_str()),
            Some("c")
        );
        // A node does not compare with itself, and a node that is alone
        // is the first.
        let rows = vec![(member_row("a", MemberState::Active, 300), None)];
        assert!(reference(&rows, Some(&NodeId("a".into()))).is_none());
        assert!(reference(&[], None).is_none());
    }

    /// [5.2b3] A node that differs in an item that must be the same is
    /// refused with `node.mismatch`, and the item is named.
    #[test]
    fn a_mismatch_names_the_item_and_the_node() {
        let difference = Difference {
            item: "signing key".to_owned(),
            required: true,
        };
        let mut other = row("n0", mark());
        other.name = "n0".to_owned();
        let refusal = mismatch_refusal(&difference, &other);
        assert_eq!(refusal.code, ErrorCode::NodeMismatch);
        assert!(
            refusal.message.contains("signing key"),
            "{}",
            refusal.message
        );
        assert!(refusal.message.contains("n0"), "{}", refusal.message);
        assert!(
            refusal.text().contains("node.mismatch"),
            "{}",
            refusal.text()
        );
    }
}
