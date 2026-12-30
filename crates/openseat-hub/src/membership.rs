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
//! **Several members** (C90, removed by piece 5.2e2). The joining
//! transaction was given a rule "alone" until then (while another member
//! with a fresh heartbeat exists that this process cannot succeed, wait
//! 35 seconds and stop with `storage.database_in_use`); every build now
//! passes it as false, so a build admits several members. The store
//! keeps the rule as a primitive that its own tests use.
//!
//! **Rejoining** (C92). A Hub whose heartbeat answers "gone" was declared
//! gone. It is the same process, with what it runs still in its memory.
//! It cancels the work of the earlier member, joins as a new member,
//! takes back what it may keep, and is `active` again. Until its new row
//! is decided it answers its readiness as it did before.
//!
//! **A replaced Hub pod** (stage 6, piece 6.1-G; C33 (b), (c)). A Hub
//! container restarted in the same pod keeps its runtime directory, and
//! the lock proves as above. A pod that is replaced has a new runtime
//! directory, so the lock never proves it: the Hub records its own pod in
//! `member_pods` once it joins ([`PodFacts`]), if a fresh `get` of that
//! pod answers its own UID (otherwise it records nothing and uses no pod
//! proof: its variables are not the cluster's word), and a later Hub of the same
//! name whose lock does not prove an earlier row asks the cluster for the
//! pod that row recorded. When a fresh `get` shows that pod gone (no pod
//! of that name, or one of another UID), the row is proven as by the
//! lock: the Hub succeeds it at once, or takes back from it (C100).
//! Without that answer the row is unknown, and the Hub takes the slow path
//! of C106: it waits for the row's heartbeat to go stale.

use openseat_exec::remote::succession::{HubPods, MemberPod, PodPlace, PodSeen};
use openseat_store::model::EndedDeployment;
use openseat_store::model::{
    Beat, Beaten, EndedWhy, HostMark, JoinRefused, JoinRule, Member, MemberActivated, MemberState,
    Millis, NewMember, NodeId, Release,
};
use openseat_store::repo::{MemberRepo, RemoteRepo, StoreError};
use openseat_store::{DatabaseKind, Follow, HeldMember, HubStore, MemberHold, lease_clock};
use openseat_types::ErrorCode;
use openseat_types::config::HubConfig;
use openseat_types::paths::Layout;
use std::collections::{BTreeMap, BTreeSet};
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
/// How long a joining Hub waits for a command's lease: as the second Hub
/// of 5.1 waited for the `hub` lease.
pub const COMMAND_WAIT: Duration = crate::database::START_WAIT;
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

/// The wait of §4 for a run grace: after it, what a node that went silent
/// ran has been stopped by its deadlines. A row that ended as `silent`
/// longer ago is not taken back at a start (C100). It is the deployer's
/// (C118(8)).
pub use openseat_deploy::janitor::wait_of;

/// What a member publishes with its heartbeat (stage 5, piece 5.2c2).
pub use crate::shared::{Published, PublishedStorage};

/// What adds to a published value before each heartbeat (stage 5, piece
/// 5.2c2): it reads memory only.
pub type Publisher = Arc<dyn Fn(&mut Published) + Send + Sync>;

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

/// The mark of a Hub that runs as a pod: its boot identifier names the
/// pod's UID too, so that the lock proves a container restarted in the
/// same pod only (C33 (a)). A replaced pod's runtime directory is a new
/// memory-backed emptyDir, which on one node can have the former lock
/// file's device and inode numbers; the cluster showed such a pod taken
/// for the former process by its lock. A pod of another UID is proven by
/// the cluster's answer (C33 (b)).
pub fn in_pod(mut mark: HostMark, pods: &PodFacts) -> HostMark {
    if let Some(own) = &pods.own
        && !mark.boot_id.is_empty()
    {
        mark.boot_id = format!("{} pod {}", mark.boot_id, own.uid);
    }
    mark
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
    member.host.is_same_host(mark)
}

/// The case of a start, from the rows of the node's name, this host's
/// mark, the wait of §4 and the database's time. It has no effect.
pub fn case_of(
    rows: &[(Member, Option<Beat>)],
    mark: &HostMark,
    wait: Duration,
    now: Millis,
) -> StartCase {
    case_with(rows, mark, &BTreeSet::new(), wait, now)
}

/// [`case_of`], where the rows `pod_gone` names are proven too: the pod
/// each recorded in `member_pods` was shown gone by the cluster (C33
/// (b)). A replaced Hub pod has a new runtime directory, so the lock of
/// C93 cannot prove such a row; the cluster's answer stands in for it.
pub fn case_with(
    rows: &[(Member, Option<Beat>)],
    mark: &HostMark,
    pod_gone: &BTreeSet<NodeId>,
    wait: Duration,
    now: Millis,
) -> StartCase {
    let proven =
        |member: &Member, mark: &HostMark| proven(member, mark) || pod_gone.contains(&member.id);
    let wait = millis(wait);
    // A row that can be succeeded: not ended, or left with work running
    // and not yet cleaned. The index allows one row that is not ended.
    for (member, _) in rows {
        if !member.state.is_ended() {
            return if proven(member, mark) {
                StartCase::Succeed(member.id.clone())
            } else {
                StartCase::WaitThenJoin(member.id.clone())
            };
        }
        if left_running(member) && proven(member, mark) {
            return StartCase::Succeed(member.id.clone());
        }
    }
    // Rows that ended while the host lived, not longer ago than the wait.
    let mut back: Vec<&Member> = rows
        .iter()
        .map(|(member, _)| member)
        .filter(|member| taken_back(member, wait, now) && proven(member, mark))
        .collect();
    if back.is_empty() {
        return StartCase::New;
    }
    back.sort_by_key(|member| member.created_at);
    StartCase::TakeBack(back.into_iter().map(|member| member.id.clone()).collect())
}

fn millis(wait: Duration) -> Millis {
    Millis::try_from(wait.as_millis()).unwrap_or(Millis::MAX)
}

/// A row that left with work running and was not cleaned: a start may
/// succeed it, however long ago it left.
fn left_running(member: &Member) -> bool {
    member.state == MemberState::Left
        && member.ended_why == Some(EndedWhy::StoppedRunning)
        && member.cleaned_at.is_none()
}

/// A row that ended while its host lived (declared silent, or left with
/// work running and cleaned), not longer ago than `wait`: a start takes
/// back from it (C100).
fn taken_back(member: &Member, wait: Millis, now: Millis) -> bool {
    let silent = member.state == MemberState::Gone && member.ended_why == Some(EndedWhy::Silent);
    let left_cleaned = member.state == MemberState::Left
        && member.ended_why == Some(EndedWhy::StoppedRunning)
        && member.cleaned_at.is_some();
    let since = member.last_beat_at.or(member.ended_at).unwrap_or(0);
    (silent || left_cleaned) && now.saturating_sub(since) <= wait
}

/// Whether [`case_with`] can act on the row, given its proof: not ended,
/// [`left_running`], or [`taken_back`]. Exactly these rows are worth a
/// question to the cluster about their pod ([`pods_gone`]).
fn usable(member: &Member, wait: Millis, now: Millis) -> bool {
    !member.state.is_ended() || left_running(member) || taken_back(member, wait, now)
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
    /// How long the start waits for a command's lease: [`COMMAND_WAIT`]
    /// for a Hub.
    pub wait: Duration,
    /// The Hub's directories: the member's file is written below the
    /// data directory (C104).
    pub layout: Layout,
    /// Where the Hub runs as a pod, and what reads the Hub's pods (C33
    /// (b)): [`PodFacts::default`] for a Hub that is no pod.
    pub pods: PodFacts,
}

/// Where this Hub runs as a pod, and what reads the Hub's pods: for the
/// proof of a succession of a replaced Hub pod (C33 (b), piece 6.1-G).
/// A join uses them only once a `get` of `own` through `pods` answered
/// `own`'s UID ([`PodFacts::checked`]). Then the Hub records its pod in
/// `member_pods`, and asks the cluster for the pod an earlier row of its
/// name recorded. Otherwise: only the lock proves (C93).
#[derive(Clone, Default)]
pub struct PodFacts {
    pub own: Option<PodPlace>,
    pub pods: Option<Arc<dyn HubPods>>,
}

impl PodFacts {
    /// From the variables of the downward API that the chart sets, and the
    /// cluster's API as a pod reaches it. A Hub that is no pod has
    /// neither; variables that are set only in part are a warning, and
    /// nothing is recorded or asked.
    /// As this Hub runs: outside the cluster ([`PodFacts::outside`]) when
    /// its `kubernetes` entries name `api_server`, else from the
    /// environment.
    pub fn for_hub(config: &HubConfig) -> PodFacts {
        if config.kubernetes_outside() {
            return PodFacts::outside(PodPlace::from_environment());
        }
        PodFacts::from_environment()
    }

    /// A Hub outside the cluster is no pod (stage 6, §10, C82): no pod of
    /// its own, nothing read of the Hub's pods, whatever variables of a
    /// pod the process has (`place`), which are said and not used. Only
    /// the lock, or a stale heartbeat, lets it succeed (C93).
    pub fn outside(place: Result<Option<PodPlace>, String>) -> PodFacts {
        if !matches!(place, Ok(None)) {
            tracing::warn!(
                "variables of a pod are set, and they are not used: {}",
                openseat_exec::remote::succession::NO_POD_OUTSIDE
            );
        }
        PodFacts::default()
    }

    pub fn from_environment() -> PodFacts {
        let own = match PodPlace::from_environment() {
            Ok(own) => own,
            Err(why) => {
                tracing::warn!("{why}");
                None
            }
        };
        let pods = own
            .as_ref()
            .and_then(|_| openseat_exec::remote::succession::KubeHubPods::in_cluster());
        PodFacts { own, pods }
    }

    /// Whether `recorded` is this very pod: a container restarted in the
    /// same pod, which only the lock proves (C33 (a)).
    fn is_own(&self, recorded: &MemberPod) -> bool {
        self.own.as_ref().is_some_and(|own| {
            own.uid == recorded.pod_uid
                && own.name == recorded.pod_name
                && own.namespace == recorded.namespace
        })
    }

    /// What a join may use of these facts: all of them once a fresh `get`
    /// of this Hub's own pod (its namespace and name) answered its own
    /// UID, nothing otherwise (piece 6.1-G). The variables are only what
    /// the pod's manifest says: a manifest outside the chart may name a
    /// UID that is no pod's, or a pod deleted by force may still run its
    /// container. Unchecked, its pod is not recorded (a later Hub of the
    /// name would see the real pod's UID differ and take over a live
    /// member), and no other member's pod is asked about (a process whose
    /// own pod is gone does not succeed anyone by the pod proof): the
    /// lock and the slow path decide.
    async fn checked(&self) -> PodFacts {
        let Some(own) = &self.own else {
            return PodFacts::default();
        };
        let place = format!("`{}/{}` (uid {})", own.namespace, own.name, own.uid);
        let Some(lookup) = self.pods.as_deref() else {
            tracing::warn!(
                "this Hub's pod {place} cannot be checked: the cluster's API is not reachable from this process. Its pod is not recorded; a Hub that replaces it waits for its heartbeat to go stale"
            );
            return PodFacts::default();
        };
        match openseat_exec::remote::succession::seen(lookup, &own.row("")).await {
            PodSeen::Present => self.clone(),
            PodSeen::Gone => {
                tracing::warn!(
                    "the variables of this Hub name the pod {place}, which the cluster's API does not show (no pod of the name, or one of another uid): a manifest outside the chart, or a pod deleted while its container runs on. Its pod is not recorded and the pods of earlier members prove nothing: only the lock, or a stale heartbeat, lets this Hub succeed"
                );
                PodFacts::default()
            }
            PodSeen::Unknown(why) => {
                tracing::warn!(
                    "this Hub's pod {place} could not be checked ({why}): its pod is not recorded and the pods of earlier members prove nothing: only the lock, or a stale heartbeat, lets this Hub succeed"
                );
                PodFacts::default()
            }
        }
    }

    /// Records this member's pod. A row that cannot be written leaves the
    /// next Hub without the proof, on the slow path: a warning.
    async fn record(&self, store: &HubStore, id: &NodeId) {
        let Some(own) = &self.own else {
            return;
        };
        if let Err(e) = store.set_member_pod(&own.row(id.as_str())).await {
            tracing::warn!(
                "the pod of this member could not be recorded ({e}): a Hub that replaces this \
                 pod will wait for its heartbeat to go stale before it takes over"
            );
        }
    }
}

/// The rows of `rows` whose recorded pod a fresh `get` shows gone (C33
/// (b), C71 (1)), with what each recorded. Asked only for rows the lock
/// does not prove and that [`case_with`] could act on ([`usable`]): not
/// ended; left with work running and not cleaned, however long ago (as
/// `case_with` succeeds it); or ended while its host lived within the
/// wait (as it takes back). A row with no recorded pod, a pod that is
/// this one, and every answer that is not "gone" prove nothing.
async fn pods_gone(
    store: &HubStore,
    rows: &[(Member, Option<Beat>)],
    mark: &HostMark,
    pods: &PodFacts,
    wait: Duration,
    now: Millis,
) -> BTreeMap<NodeId, MemberPod> {
    let mut gone = BTreeMap::new();
    let Some(lookup) = pods.pods.as_deref() else {
        return gone;
    };
    let wait = millis(wait);
    for (member, _) in rows {
        if proven(member, mark) || !usable(member, wait, now) {
            continue;
        }
        let recorded = match store.member_pod(member.id.as_str()).await {
            Ok(Some(recorded)) => recorded,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(
                    member = %member.id,
                    "the pod of the earlier member could not be read from the database ({e}): \
                     not shown gone"
                );
                continue;
            }
        };
        if pods.is_own(&recorded) {
            continue;
        }
        match openseat_exec::remote::succession::seen(lookup, &recorded).await {
            PodSeen::Gone => {
                tracing::info!(
                    member = %member.id,
                    "the pod `{}/{}` (uid {}) of the earlier member is gone",
                    recorded.namespace,
                    recorded.pod_name,
                    recorded.pod_uid
                );
                gone.insert(member.id.clone(), recorded);
            }
            PodSeen::Present => {
                tracing::info!(
                    member = %member.id,
                    "the pod `{}/{}` (uid {}) of the earlier member is still there",
                    recorded.namespace,
                    recorded.pod_name,
                    recorded.pod_uid
                );
            }
            PodSeen::Unknown(why) => {
                tracing::warn!(
                    member = %member.id,
                    "the pod `{}/{}` of the earlier member was not shown gone: {why}. Its \
                     ownership is unknown: this Hub waits for its heartbeat to go stale",
                    recorded.namespace,
                    recorded.pod_name
                );
            }
        }
    }
    gone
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

/// A step of a rejoin that may fail: the node then does not become active.
type JoinStep = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// The claims of places held back, from the wait for those under way.
type HoldClaims = Pin<Box<dyn Future<Output = openseat_dispatch::ClaimsPaused> + Send>>;

/// What the Hub does at the steps of a rejoin (C92). Set once, before
/// the Hub serves.
pub struct RejoinSteps {
    /// Before the node is a new member: no place is claimed until the
    /// answer is dropped. A claim made after the handle follows the new
    /// member and before step 3 is over would make that member the holder
    /// of a space that nobody holds, and step 3 would keep what it must
    /// stop (C75, C95).
    pub hold_claims: Box<dyn Fn() -> HoldClaims + Send + Sync>,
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
    pub joined: Box<dyn Fn(NodeId, NodeId) -> JoinStep + Send + Sync>,
    /// After step 3, once places may be claimed again: what still runs is
    /// compared with the places the new member has.
    pub compare: Box<dyn Fn() -> Step + Send + Sync>,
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
    /// What this node records for the likeness of §6 (piece 5.2b3).
    fingerprints: Mutex<BTreeMap<String, String>>,
    node_timeout: Duration,
    wait: Duration,
    lock: RuntimeLock,
    mark: HostMark,
    /// The pod this Hub runs in, and what reads the Hub's pods (C33).
    pods: PodFacts,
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
    /// No heartbeat is sent while set: a test's frozen Hub
    /// ([`Membership::pause_heartbeats`]).
    paused: AtomicBool,
    /// Set once this process is no member and will not be one again.
    lost: watch::Sender<bool>,
    why_lost: Mutex<Option<Refusal>>,
    published: Mutex<Option<String>>,
    /// What a draining node last found of its work (piece 5.2e1): `0`
    /// nothing said, `1` something is left, `2` it is empty. Published
    /// with each heartbeat.
    emptied: std::sync::atomic::AtomicU8,
    /// What a drain waits for and nobody sees, published as warnings.
    drain_waits: Mutex<Vec<String>>,
    /// Adds to what the heartbeats publish, each time (stage 5, piece
    /// 5.2c2).
    publisher: Mutex<Option<Publisher>>,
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
    Held(Box<MemberHold>, StartCase, BTreeMap<NodeId, MemberPod>),
    /// Refused for now, for this reason: asked again until the wait of
    /// its kind is over.
    Wait(Waiting, Refusal),
    Refused(Refusal),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Waiting {
    /// A command holds the `hub` lease.
    Command,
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
        let mark = in_pod(host_mark(&facts.lock), &facts.pods);
        if let Some(warning) = suspended_warning() {
            tracing::warn!("{warning}");
        }
        // The markers are in the messages so that they are in the binary of
        // such a build, and of no other: `scripts/build-release.sh` and
        // `scripts/build-image.sh` refuse a Hub that has it.
        #[cfg(feature = "test-hooks")]
        tracing::warn!(
            "OPENSEAT-TEST-HOOKS-BUILD: this Hub was built with the feature `test-hooks`, \
             which no release has. It reads the variables of the tests of several nodes: NOT \
             FOR PRODUCTION"
        );
        #[cfg(feature = "test-serial")]
        tracing::warn!(
            "OPENSEAT-TEST-SERIAL-BUILD: this Hub was built with the feature `test-serial`, \
             which no release has. `OPENSEAT_TEST_SERIAL` sets the release serial it compares \
             by: NOT FOR PRODUCTION"
        );
        let node_timeout = config.cluster.node_timeout.as_std();
        let wait = wait_of(config.cluster.run_grace.as_std());
        // The join comes first, as before this piece (C121(1)): a start
        // whose keys cannot be read joins, ends what the earlier member
        // left, and is then refused by the start itself, which reads the
        // keys; the next start writes what the join ended. The keys for
        // the fingerprint are read after the join.
        let none = BTreeMap::new();
        let (hold, case, by_pod) = join_as(
            store,
            Own {
                name: &facts.name,
                platform: &facts.platform,
                fingerprints: &none,
                pods: &facts.pods,
            },
            &mark,
            node_timeout,
            wait,
            Some(facts.wait),
        )
        .await
        .map_err(|refusal| refusal.text())?;
        // Through the member's own handle: on PostgreSQL the handle the
        // store was opened with writes nothing but a join once a member
        // is held, and the write would be refused (the store's fence).
        let fingerprints = match recorded_fingerprints(&hold, config, &facts.platform).await {
            Ok(fingerprints) => fingerprints,
            Err(refusal) => {
                // The row this start made is ended again, so that the
                // next start is not kept out by it; a store that is away
                // leaves the row to time out. What the member before it
                // left has not been adopted, and may run.
                if let Err(e) = hold.leave(true).await {
                    tracing::warn!(
                        "the member of this start could not be ended after the refusal: {e}"
                    );
                }
                return Err(refusal.text());
            }
        };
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
            fingerprints: Mutex::new(fingerprints),
            node_timeout,
            wait,
            lock: facts.lock,
            mark,
            pods: facts.pods,
            id: Mutex::new(hold.id().clone()),
            state: watch::channel(MemberState::Joining).0,
            shown: watch::channel(MemberState::Joining).0,
            handle: watch::channel(handle).0,
            following,
            follow,
            beat_sent_at: AtomicU64::new(ms(hold.beat_sent_at())),
            paused: AtomicBool::new(false),
            hold: tokio::sync::Mutex::new(Some(*hold)),
            lost: watch::channel(false).0,
            why_lost: Mutex::new(None),
            published: Mutex::new(None),
            emptied: std::sync::atomic::AtomicU8::new(0),
            drain_waits: Mutex::default(),
            publisher: Mutex::new(None),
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
            shared: crate::shared::Shared::new(store.kind(), facts.layout),
        });
        // The trial as root is made by the helper, where a backend
        // works with it (C68, C117(8)).
        membership
            .shared
            .set_helper(crate::shared::helper_socket(config));
        membership
            .shared
            .set_sockets_at(crate::shared::SocketsAt::of(config));
        *locked(&membership.joined_as) = Some(membership.note_case(&case, &by_pod));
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
                    if membership.paused.load(Ordering::SeqCst) {
                        continue;
                    }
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
    fn note_case(&self, case: &StartCase, by_pod: &BTreeMap<NodeId, MemberPod>) -> String {
        match case {
            StartCase::Succeed(earlier) => {
                *locked(&self.succeeded) = Some(earlier.clone());
                match by_pod.get(earlier) {
                    Some(pod) => format!(
                        "this Hub took over from the earlier member of its node (member \
                         {earlier}), whose pod `{}/{}` (uid {}) the cluster shows gone",
                        pod.namespace, pod.pod_name, pod.pod_uid
                    ),
                    None => format!(
                        "this Hub took over from the earlier process of its node (member \
                         {earlier})"
                    ),
                }
            }
            StartCase::TakeBack(rows) => {
                locked(&self.takes_back).extend(rows.iter().cloned());
                let pods = rows.iter().filter(|row| by_pod.contains_key(row)).count();
                format!(
                    "this Hub joined as a new member; {} earlier row(s) of its node ended while \
                     the host lived{}, and what they still run is taken back",
                    rows.len(),
                    if pods > 0 {
                        format!(" or their pod is gone ({pods})")
                    } else {
                        String::new()
                    }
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

    /// The likeness of §6 (piece 5.2b3): this member's fingerprints are
    /// compared with those of the active member that has been one
    /// longest among those that record fingerprints (C136(2)). A
    /// difference in an item that must be equal is a refusal with the
    /// code `node.mismatch`, which names the items; the node stays
    /// `joining`. Differences that are only shown are not a refusal.
    /// With no other active member that records fingerprints this node
    /// is the first, and its values become the cluster's. A member of a
    /// release before the piece records none: it cannot be compared, and
    /// the log says so. Nothing is compared on SQLite.
    pub async fn check_alike(&self) -> Result<(), Refusal> {
        if self.kind != DatabaseKind::Postgres {
            return Ok(());
        }
        let (id, _) = self.own_row().await?;
        let rows = self.base.members().await.map_err(|e| {
            Refusal::new(
                ErrorCode::StorageDatabaseUnavailable,
                format!("the members could not be read to compare this node with them: {e}"),
            )
        })?;
        let others = || {
            rows.iter()
                .map(|(member, _)| member)
                .filter(|member| member.state == MemberState::Active && member.id != id)
        };
        let Some(reference) = reference_of(&rows, Some(&id)) else {
            let unrecorded = others().count();
            if unrecorded > 0 {
                tracing::warn!(
                    "{unrecorded} active member(s) record no fingerprints (a release before this \
                     piece): this node is not compared with them, and its values are the \
                     cluster's until a member of this piece is active"
                );
            }
            return Ok(());
        };
        let unrecorded = others()
            .filter(|member| member.fingerprints.is_empty())
            .count();
        if unrecorded > 0 {
            tracing::warn!(
                "{unrecorded} active member(s) record no fingerprints (a release before this \
                 piece): they are not compared with the node `{}`",
                reference.name
            );
        }
        let found =
            crate::likeness::differences(&locked(&self.fingerprints), &reference.fingerprints);
        match crate::likeness::mismatch_text(&found, &reference.name) {
            Some(text) => Err(Refusal::new(ErrorCode::NodeMismatch, text)),
            None => Ok(()),
        }
    }

    /// The fingerprint of the definitions on disk now, or `None` where
    /// the keys give none.
    async fn content_types_now(&self, config: &HubConfig) -> Result<Option<String>, Refusal> {
        let config = config.clone();
        crate::shared::once(move || -> Result<Option<String>, String> {
            let keys = openseat_secrets::Keys::load(&config.server.keys_dir)
                .map_err(|e| format!("the keys cannot be read: {e}"))?;
            Ok(crate::likeness::content_types_fingerprint(&config, &keys))
        })
        .await
        .map_err(|_| "the keys directory did not answer".to_owned())
        .and_then(|found| found)
        .map_err(|why| Refusal::new(ErrorCode::StorageDatabaseUnavailable, why))
    }

    /// A `content-types reload` (C158(1), C159): the definitions on disk
    /// now are compared with what the other active members recorded. The
    /// reload may go on when the new fingerprint equals that of at least
    /// one of them, or when none other records one (a node that is alone),
    /// or when the operator says `first`: the first node of a rolling
    /// change has no other that has the new files. Otherwise it is refused
    /// with `node.mismatch`. Whether `first` was needed is the answer.
    /// Nothing is recorded here: the node records what it has once the
    /// definitions are loaded ([`Membership::record_content_types`]).
    /// Nothing is compared on SQLite. A member that crashed and is still
    /// `active` counts until it is declared gone.
    pub async fn content_types_alike(
        &self,
        config: &HubConfig,
        first: bool,
    ) -> Result<bool, Refusal> {
        if self.kind != DatabaseKind::Postgres {
            return Ok(false);
        }
        let Some(own) = self.content_types_now(config).await? else {
            return Ok(false);
        };
        let (id, _) = self.own_row().await?;
        let rows = self.base.members().await.map_err(|e| {
            Refusal::new(
                ErrorCode::StorageDatabaseUnavailable,
                format!("the members could not be read to compare the definitions: {e}"),
            )
        })?;
        let theirs: Vec<(&str, &String)> = rows
            .iter()
            .map(|(member, _)| member)
            .filter(|member| member.state == MemberState::Active && member.id != id)
            .filter_map(|member| {
                member
                    .fingerprints
                    .get(crate::likeness::CONTENT_TYPES)
                    .map(|recorded| (member.name.as_str(), recorded))
            })
            .collect();
        if theirs.is_empty() || theirs.iter().any(|(_, recorded)| **recorded == own) {
            return Ok(false);
        }
        if first {
            return Ok(true);
        }
        let names: Vec<String> = theirs.iter().map(|(name, _)| format!("`{name}`")).collect();
        Err(Refusal::new(
            ErrorCode::NodeMismatch,
            format!(
                "the content type definitions here are not like those of any other active node \
                 (`{}`: {}). Definition files must be identical on every node: change them on \
                 every node, reload on one node with `--first`, then reload on each of the others",
                crate::likeness::CONTENT_TYPES,
                names.join(", ")
            ),
        ))
    }

    /// Records the fingerprint of the definitions that are loaded now, in
    /// this member's row and in its memory (C159). The row is written
    /// first, and the memory follows only when it was: a write that fails
    /// leaves both as they were, and the reload says so.
    ///
    /// The fingerprint is made here from the files on disk, which are read
    /// again: the loaded definitions do not carry the one they were made
    /// from, so a file changed between the load and this call would be
    /// recorded as loaded. The window is short and the next reload
    /// corrects it.
    ///
    /// The membership's lock is held only to copy out the store and the
    /// member's id: the write retries for up to five seconds, and the
    /// heartbeats must not wait for it.
    pub async fn record_content_types(&self, config: &HubConfig) -> Result<(), Refusal> {
        if self.kind != DatabaseKind::Postgres {
            return Ok(());
        }
        let Some(own) = self.content_types_now(config).await? else {
            return Ok(());
        };
        let all = {
            let mine = locked(&self.fingerprints);
            if mine.get(crate::likeness::CONTENT_TYPES) == Some(&own) {
                return Ok(());
            }
            let mut all = mine.clone();
            all.insert(crate::likeness::CONTENT_TYPES.to_owned(), own);
            all
        };
        let held = {
            let hold = self.hold.lock().await;
            hold.as_ref().map(|hold| (hold.store(), hold.id().clone()))
        };
        let Some((store, id)) = held else {
            return Err(Refusal::new(
                ErrorCode::StorageDatabaseUnavailable,
                "the Hub is no member of its database's cluster any more",
            ));
        };
        match write_fingerprints(|| store.record_member_fingerprints(&id, &all)).await {
            Ok(true) => {
                *locked(&self.fingerprints) = all;
                Ok(())
            }
            Ok(false) => Err(Refusal::new(
                ErrorCode::StorageDatabaseUnavailable,
                "the definitions are in use, but this node's row ended before their \
                 fingerprint was recorded",
            )),
            Err(e) => Err(Refusal::new(
                ErrorCode::StorageDatabaseUnavailable,
                format!(
                    "the definitions were loaded and are in use, but their fingerprint could \
                     not be recorded ({}); reload again",
                    openseat_store::repo::composed_cause(&e.to_string())
                ),
            )),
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

    /// What `/ready` answers (C103, C80): `200` for an active member,
    /// `404` while the member drains, and while its data directory is
    /// stuck and another member's answers, `503` for a member that is not
    /// active. Reads memory only.
    pub fn readiness(&self) -> crate::shared::Ready {
        // A draining member keeps its browsers and gets no new ones (C80).
        if self.is_draining() {
            return crate::shared::Ready::KeepOnly;
        }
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
        let mut said_unconfirmed = false;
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
                Ok(
                    activated @ (MemberActivated::Yes
                    | MemberActivated::Draining(_)
                    | MemberActivated::DrainDropped),
                ) => {
                    self.shared.set_not_seen(false);
                    self.shared.set_unconfirmed(false);
                    // A node whose earlier member was draining and was
                    // declared gone is activated into the drain, in the
                    // database's one write: it is never `active` here
                    // either (C109, piece 5.2e1).
                    let state = if matches!(activated, MemberActivated::Draining(_)) {
                        tracing::info!(
                            node = %self.name,
                            "this node was draining: it drains as this member too, and takes no \
                             new work"
                        );
                        MemberState::Draining
                    } else {
                        MemberState::Active
                    };
                    if matches!(activated, MemberActivated::DrainDropped) {
                        tracing::warn!(
                            node = %self.name,
                            "this node was draining, but no other member is active: it does not \
                             drain as this member, which is active. Nothing would serve otherwise"
                        );
                        let id = self.id();
                        if let Err(e) = self
                            .following
                            .record_node_event("node.drain_dropped", id.as_str(), &self.name)
                            .await
                        {
                            tracing::debug!("the event `node.drain_dropped` was not recorded: {e}");
                        }
                    }
                    self.state.send_replace(state);
                    self.shown.send_replace(state);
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
                Ok(MemberActivated::Unconfirmed) => {
                    // The second node of the installation waits for the
                    // one confirmation of C98, with the node asked
                    // again each second (C112(7)).
                    if !said_unconfirmed {
                        tracing::warn!(
                            node = %self.name,
                            "{}",
                            crate::shared::unconfirmed_text()
                        );
                        said_unconfirmed = true;
                    }
                    self.shared.set_unconfirmed(true);
                    Refusal::new(
                        ErrorCode::NodeUnconfirmed,
                        "an administrator to confirm that the installation's spaces may run on \
                         several nodes (`openseat admin nodes confirm --yes`)",
                    )
                }
                Ok(MemberActivated::NotSeen) => {
                    self.shared.set_unconfirmed(false);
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

    /// For tests: a Hub frozen as a process that is stopped is (`true`)
    /// sends no heartbeat until it is thawed (`false`); what else it does
    /// goes on.
    #[doc(hidden)]
    pub fn pause_heartbeats(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    /// Whether this process's member still holds what it holds (piece
    /// 6.1-G): it is not lost, its row is not ended as far as it knows
    /// (not between a heartbeat that found it gone and a rejoin), and its
    /// last heartbeat is young enough for the database's fence. A former
    /// Hub that runs on beside its successor changes no claim of a user
    /// id from then (C71 (2)). It reads memory only.
    pub fn is_current(&self) -> bool {
        !self.is_lost()
            && !matches!(*self.state.borrow(), MemberState::Gone | MemberState::Left)
            && self.age() <= STOP_WORK_AFTER
    }

    /// Whether the member may end what it runs: as [`Membership::can_work`],
    /// and also while it drains (stage 5, piece 5.2e1).
    pub fn can_wind_down(&self) -> bool {
        !self.is_lost()
            && matches!(
                *self.state.borrow(),
                MemberState::Active | MemberState::Draining
            )
            && self.age() <= STOP_WORK_AFTER
            && !self.shared.stops_work()
    }

    /// Whether `/ready` may answer `200`: the member is `active`, or it
    /// is rejoining and was active before (C92).
    pub fn serves(&self) -> bool {
        !self.is_lost() && *self.shown.borrow() == MemberState::Active
    }

    /// Whether the member drains: an administrator ended its work with
    /// `drain`, and this node has seen it (piece 5.2e1).
    pub fn is_draining(&self) -> bool {
        !self.is_lost() && *self.shown.borrow() == MemberState::Draining
    }

    /// Whether `/serving` may answer `200`: the member is `active` or
    /// `draining` (piece 5.2e1, C80).
    pub fn serving(&self) -> bool {
        self.serves() || self.is_draining()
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

    /// What the node says of its work while it drains: `Some(true)` when
    /// it has no instance, run or build left (piece 5.2e1). `None` when it
    /// says nothing. `waits` says what the drain waits for that no count of
    /// instances shows: the node's warnings have it.
    pub fn report_empty(&self, empty: Option<bool>, waits: Vec<String>) {
        *locked(&self.drain_waits) = waits;
        let value = match empty {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        };
        self.emptied.store(value, Ordering::SeqCst);
    }

    /// Adds to what the next heartbeats publish: `more` is asked for
    /// the value of [`crate::shared::Published`] each time, before it
    /// is stored (stage 5, piece 5.2c2). It reads memory only: the
    /// heartbeat touches nothing on the data directory (C74).
    pub fn publish_with(&self, more: Publisher) {
        *locked(&self.publisher) = Some(more);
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
        let published = locked(&self.published).clone().or_else(|| {
            let mut published = self.shared.published();
            if let Some(more) = locked(&self.publisher).as_ref() {
                more(&mut published);
            }
            published.empty = match self.emptied.load(Ordering::SeqCst) {
                0 => None,
                1 => Some(false),
                _ => Some(true),
            };
            let waits = locked(&self.drain_waits);
            published.warnings.extend(waits.iter().cloned());
            Some(published.text())
        });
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
        // From here to the end of step 3 no place is claimed. It ends with
        // this function too, on every way out of it: a node that leaves
        // claims nothing while it stops what it runs. The claims under way
        // are waited for here and not later: once the new row exists its
        // heartbeat must go on.
        let claims = match self.steps.get() {
            Some(steps) => Some((steps.hold_claims)().await),
            None => None,
        };
        // Step 2: a new member row, and a new handle.
        let mine = locked(&self.fingerprints).clone();
        let joined = join_as(
            &self.base,
            Own {
                name: &self.name,
                platform: &self.platform,
                fingerprints: &mine,
                pods: &self.pods,
            },
            &self.mark,
            self.node_timeout,
            self.wait,
            None,
        )
        .await;
        let (hold, case, _) = match joined {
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
        if let Some(steps) = self.steps.get()
            && let Err(why) = (steps.joined)(earlier.clone(), now.clone()).await
        {
            // What another member may run now was not stopped: this node
            // does not become active (C75, C95).
            tracing::error!("this Hub could not rejoin and leaves: {why}");
            (steps.refused)().await;
            *locked(&self.why_lost) = Some(Refusal::new(ErrorCode::NodeSpaceElsewhere, why));
            self.shown.send_replace(MemberState::Gone);
            self.lost.send_replace(true);
            return;
        }
        // What must not run is over: places are claimed again, and what the
        // node keeps is compared with what the succession gave it.
        drop(claims);
        if let Some(steps) = self.steps.get() {
            (steps.compare)().await;
        }
        // Step 4: the checks of the shared directory run again: the new
        // member writes its file, reads the oldest member's, and waits
        // to be seen again (C117(12)). The likeness of §6 is checked
        // after them (C146).
        let own = self.check_shared_patiently(REJOIN_PATIENCE).await;
        if let Err(refusal) = match own {
            Ok(()) => self.check_alike().await,
            Err(refusal) => Err(refusal),
        } {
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

/// Joins as a new member of the node `name`. A start (`start_wait`) waits
/// that long, 35 s for a Hub, for a command's lease and, under the rule
/// "alone", for another member; and 45 s for a fresh row of the name that
/// this host cannot succeed. A rejoin (`None`) waits for a command's
/// lease alone: another member in its place refuses it at once.
/// The active member that has been one longest among those that record
/// fingerprints, other than `own`: the cluster's values are its values
/// (§6). `rows` are oldest first. A member of a release before the piece
/// recorded none and is never the reference (C136(2)).
pub fn reference_of<'a>(
    rows: &'a [(Member, Option<Beat>)],
    own: Option<&NodeId>,
) -> Option<&'a Member> {
    rows.iter()
        .map(|(member, _)| member)
        .filter(|member| {
            member.state == MemberState::Active
                && Some(&member.id) != own
                && !member.fingerprints.is_empty()
        })
        .min_by_key(|member| member.created_at)
}

/// What this node records for the likeness of §6: the keys, the
/// configuration and the mount of the data directory, read in a guarded
/// thread.
async fn own_fingerprints(
    config: &HubConfig,
    platform: &str,
) -> Result<BTreeMap<String, String>, String> {
    let config = config.clone();
    let platform = platform.to_owned();
    crate::shared::once(move || {
        let keys = openseat_secrets::Keys::load_or_create(&config.server.keys_dir)
            .map_err(|e| format!("the keys cannot be read: {e}"))?;
        let mount = crate::mounts::of(&config.server.data_dir);
        // A test's stand-in layer may name the path to compare (preview
        // builds only); every call on the directory uses the real one.
        let mut config = config;
        if let Some(path) = crate::shared::Layer::from_env().data_dir_as() {
            config.server.data_dir = path;
        }
        Ok(crate::likeness::fingerprints(
            &config,
            &keys,
            mount.as_ref(),
            &platform,
        ))
    })
    .await
    .map_err(|_| "the keys directory and the data directory did not answer".to_owned())?
}

/// What this node records for the likeness of §6, after its join: what
/// [`own_fingerprints`] finds, written into the member's row through the
/// member's own handle. A node whose keys or data directory cannot be
/// read records nothing, and says so: the start itself refuses such a
/// node (C121(1)), and a member that records nothing is not compared
/// with the others (C136(2)). A write that the store does not take is
/// asked again within the join's own time; when that is over the start
/// is refused with `storage.database_unavailable` and the cause
/// (C142(2)): a node that went on without fingerprints would skip the
/// only comparison that keeps nodes with other keys or another
/// configuration out.
async fn recorded_fingerprints(
    hold: &MemberHold,
    config: &HubConfig,
    platform: &str,
) -> Result<BTreeMap<String, String>, Refusal> {
    let found = match own_fingerprints(config, platform).await {
        Ok(found) => found,
        Err(why) => {
            tracing::warn!(
                "this node records no fingerprints for the likeness of the nodes: {why}"
            );
            return Ok(BTreeMap::new());
        }
    };
    // The hold's own handle, never the one the store was opened with:
    // on PostgreSQL that one writes nothing but a join.
    let store = hold.store();
    match write_fingerprints(|| store.record_member_fingerprints(hold.id(), &found)).await {
        Ok(true) => Ok(found),
        // The row is ended or gone: asking again cannot change that.
        Ok(false) => Err(Refusal::new(
            ErrorCode::StorageDatabaseUnavailable,
            "this node's row ended before its fingerprints were recorded",
        )),
        Err(e) => Err(fingerprints_refusal(&e)),
    }
}

/// Writes the fingerprints, asking again each second while the store
/// does not answer, for as long as the join itself waits for a database
/// that does not answer ([`crate::database::STALLED_WAIT`]). A refusal
/// that asking again cannot change (the role's sign-in, TLS, a corrupt
/// database) ends the wait at once, as it does in the join.
async fn write_fingerprints<F, Fut>(mut write: F) -> Result<bool, StoreError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = openseat_store::repo::StoreResult<bool>>,
{
    let started = tokio::time::Instant::now();
    let mut said = false;
    loop {
        let e = match write().await {
            Ok(written) => return Ok(written),
            Err(e) => e,
        };
        if e.is_lasting() || started.elapsed() >= crate::database::STALLED_WAIT {
            return Err(e);
        }
        if !said {
            tracing::warn!(
                "this node's fingerprints could not be recorded: {e}; waiting up to {} s for it",
                crate::database::STALLED_WAIT.as_secs()
            );
            said = true;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// The refusal of a start whose fingerprints could not be recorded: the
/// store's own words, and `storage.database_unavailable` (C142(2)).
fn fingerprints_refusal(e: &StoreError) -> Refusal {
    Refusal::new(
        ErrorCode::StorageDatabaseUnavailable,
        format!(
            "this node's fingerprints could not be recorded: {}",
            openseat_store::repo::composed_cause(&e.to_string())
        ),
    )
}

/// What a node says of itself when it joins.
struct Own<'a> {
    name: &'a str,
    platform: &'a str,
    fingerprints: &'a BTreeMap<String, String>,
    pods: &'a PodFacts,
}

/// A join that was held: the hold, its case, and the rows proven by their
/// pod being gone.
type Held = (Box<MemberHold>, StartCase, BTreeMap<NodeId, MemberPod>);

async fn join_as(
    store: &HubStore,
    own: Own<'_>,
    mark: &HostMark,
    node_timeout: Duration,
    wait: Duration,
    start_wait: Option<Duration>,
) -> Result<Held, Refusal> {
    let Own {
        name,
        platform,
        fingerprints,
        pods,
    } = own;
    // The pod facts count only once this Hub's own pod was checked.
    let pods = &pods.checked().await;
    let rejoin = start_wait.is_none();
    let start_wait = start_wait.unwrap_or(COMMAND_WAIT);
    let started = std::time::Instant::now();
    let mut said = false;
    loop {
        let (waiting, refusal) = match try_join(
            store,
            name,
            platform,
            fingerprints,
            pods,
            mark,
            node_timeout,
            wait,
        )
        .await
        {
            Tried::Held(hold, case, by_pod) => {
                // Where this member runs, for the Hub that replaces its
                // pod (C33), through the member's own handle: on
                // PostgreSQL the handle the store was opened with writes
                // nothing but a join once a member is held.
                pods.record(&hold.store(), hold.id()).await;
                return Ok((hold, case, by_pod));
            }
            Tried::Refused(refusal) => return Err(refusal),
            Tried::Wait(waiting, refusal) => (waiting, refusal),
        };
        let limit = match waiting {
            // A rejoining node finds another member in its place: it
            // leaves at once.
            Waiting::Name if rejoin => Duration::ZERO,
            Waiting::Command => start_wait,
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
#[allow(clippy::too_many_arguments)]
async fn try_join(
    store: &HubStore,
    name: &str,
    platform: &str,
    fingerprints: &BTreeMap<String, String>,
    pods: &PodFacts,
    mark: &HostMark,
    node_timeout: Duration,
    wait: Duration,
) -> Tried {
    let unavailable = |e: &StoreError| {
        let refusal = Refusal::new(
            match e {
                StoreError::Unsupported(_) => ErrorCode::StorageDatabaseUnsupported,
                StoreError::HeldElsewhere(_) => ErrorCode::StorageDatabaseInUse,
                _ => ErrorCode::StorageDatabaseUnavailable,
            },
            format!(
                "the node `{name}` could not join: {}",
                openseat_store::repo::composed_cause(&e.to_string())
            ),
        );
        if matches!(e, StoreError::Unavailable(_)) && !e.is_lasting() {
            Tried::Wait(Waiting::Database, refusal)
        } else {
            Tried::Refused(refusal)
        }
    };
    let rows = match store.members_named(name).await {
        Ok(rows) => rows,
        Err(e) => return unavailable(&e),
    };
    let now = match store.database_now().await {
        Ok(now) => now,
        Err(e) => return unavailable(&e),
    };
    let by_pod = pods_gone(store, &rows, mark, pods, wait, now).await;
    let gone: BTreeSet<NodeId> = by_pod.keys().cloned().collect();
    let case = case_with(&rows, mark, &gone, wait, now);
    let rule = JoinRule {
        node_timeout,
        succeeds: match &case {
            StartCase::Succeed(earlier) => Some(earlier.clone()),
            _ => None,
        },
    };
    let member = NewMember {
        id: NodeId::new(),
        name: name.to_owned(),
        release: Release {
            text: openseat_types::VERSION.to_owned(),
            serial: openseat_types::release::serial(),
        },
        platform: platform.to_owned(),
        fingerprints: fingerprints.clone(),
        host: mark.clone(),
        proof: random_proof(),
    };
    let refused = match store.hold_member(&member, &rule).await {
        Ok(HeldMember::Held(hold)) => return Tried::Held(hold, case, by_pod),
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
                format!("the rows of the node `{name}` changed while it joined"),
            ),
        ),
        JoinRefused::NameHeld(member, _) => Tried::Wait(
            Waiting::Name,
            Refusal::new(
                ErrorCode::NodeNameTaken,
                format!(
                    "the name `{name}` is taken by {}, which sends heartbeats and is not the \
                     earlier process of this node on this host: a name belongs to one host. \
                     Give this node another node.name, or stop the other Hub",
                    described(&member)
                ),
            ),
        ),
        JoinRefused::Behind { serial } => Tried::Refused(Refusal::new(
            ErrorCode::NodeMismatch,
            format!(
                "a member of the cluster runs a release more than one behind this one (its \
                 serial is {serial}, this one's is {}): upgrade the nodes one release at a time",
                openseat_types::release::serial()
            ),
        )),
        JoinRefused::Ahead { serial } => Tried::Refused(Refusal::new(
            ErrorCode::NodeMismatch,
            format!(
                "a member of the cluster runs a release more than one ahead of this one (its \
                 serial is {serial}, this one's is {}): install a newer release on this node",
                openseat_types::release::serial()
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

#[cfg(test)]
mod tests {
    use super::*;

    /// [6.4-B] A Hub outside the cluster has no pod (C82): its facts are
    /// none, also where variables of a pod are set, and nothing is asked
    /// of the cluster; a Hub in the cluster reads them as before.
    #[test]
    fn a_hub_outside_has_no_pod_whatever_its_variables_say() {
        let place = PodPlace {
            namespace: "openseat".to_owned(),
            name: "openseat-hub-0".to_owned(),
            uid: "0b8a3c1e-4b5f-4f43-9d2f-7f7e2a1c9b10".to_owned(),
        };
        for given in [Ok(Some(place)), Ok(None), Err("half set".to_owned())] {
            let facts = PodFacts::outside(given);
            assert!(facts.own.is_none() && facts.pods.is_none());
        }
        let mut config = HubConfig::default();
        assert!(!config.kubernetes_outside());
        config.backends = vec![openseat_types::config::BackendConfig {
            name: "k8s".to_owned(),
            kind: openseat_types::config::BackendKind::Kubernetes,
            api_server: Some("https://192.0.2.20:6443".to_owned()),
            ..openseat_types::config::BackendConfig::unset()
        }];
        assert!(config.kubernetes_outside());
        let facts = PodFacts::for_hub(&config);
        assert!(facts.own.is_none() && facts.pods.is_none());
    }

    /// [C142(2)] A write of the fingerprints that the store does not
    /// take is asked again within the join's own time, and then the
    /// start is refused with `storage.database_unavailable`. A refusal
    /// that asking again cannot change ends the wait at once.
    #[tokio::test(start_paused = true)]
    async fn a_write_of_the_fingerprints_is_asked_again_and_then_refuses_the_start() {
        let away = || {
            Err(StoreError::Unavailable(
                "the connection was ended".to_owned(),
            ))
        };
        let mut tries = 0;
        let written = write_fingerprints(|| {
            tries += 1;
            let answer = if tries < 3 { away() } else { Ok(true) };
            async move { answer }
        })
        .await;
        assert_eq!(written, Ok(true));
        assert_eq!(tries, 3);

        let mut tries = 0;
        let refused = write_fingerprints(|| {
            tries += 1;
            async { away() }
        })
        .await;
        assert!(matches!(refused, Err(StoreError::Unavailable(_))));
        // The join's own time for a database that does not answer: five
        // seconds, one ask each second, and the last ask at the end.
        assert_eq!(tries, 6);

        let mut tries = 0;
        let lasting = write_fingerprints(|| {
            tries += 1;
            async {
                Err(StoreError::Invalid(
                    "the fingerprints cannot be written as JSON",
                ))
            }
        })
        .await;
        assert!(lasting.is_err());
        assert_eq!(
            tries, 1,
            "a refusal that asking again cannot change is not asked again"
        );

        let refusal = fingerprints_refusal(&StoreError::Unavailable(
            "the connection was ended".to_owned(),
        ));
        assert_eq!(refusal.code, ErrorCode::StorageDatabaseUnavailable);
        assert!(
            refusal.text().ends_with("(storage.database_unavailable)"),
            "{}",
            refusal.text()
        );
    }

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
                pods: PodFacts::default(),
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
            drained_at: None,
        }
    }

    /// [C136(2)] The reference is the active member that has been one
    /// longest among those that record fingerprints: a member of a
    /// release before the piece recorded none and is never the
    /// reference, so a node with other keys is still compared with a
    /// member of this piece.
    #[test]
    fn the_reference_is_the_oldest_active_member_that_records_fingerprints() {
        let recorded = |id: &str, created_at: Millis, items: &[(&str, &str)]| {
            let mut member = row(id, mark());
            member.created_at = created_at;
            member.fingerprints = items
                .iter()
                .map(|(item, value)| ((*item).to_owned(), (*value).to_owned()))
                .collect();
            member
        };
        let earlier = recorded("earlier", 1, &[]);
        let first = recorded("first", 2, &[("data_dir", "a")]);
        let second = recorded("second", 3, &[("data_dir", "b")]);
        let joining = recorded("joining", 0, &[("data_dir", "c")]);
        let mut joining = joining;
        joining.state = MemberState::Joining;
        let rows: Vec<(Member, Option<Beat>)> = [earlier, first.clone(), second, joining]
            .into_iter()
            .map(|member| (member, None))
            .collect();
        // The member of the release before the piece is older, and is
        // not the reference; nor is a member that is still joining.
        assert_eq!(
            reference_of(&rows, None).map(|member| member.id.as_str()),
            Some("first")
        );
        // The node itself is never its own reference.
        let own = first.id.clone();
        assert_eq!(
            reference_of(&rows, Some(&own)).map(|member| member.id.as_str()),
            Some("second")
        );
        // No member records fingerprints: there is nothing to compare
        // with, and this node is the first.
        let mut none = row("earlier", mark());
        none.fingerprints.clear();
        let rows = vec![(none, None)];
        assert!(reference_of(&rows, None).is_none());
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

    /// The cluster's answers on the Hub's pods, by "namespace/name", and
    /// the pods it was asked about. `None`: the API does not answer.
    struct Cluster {
        uids: Option<BTreeMap<String, String>>,
        asked: Mutex<Vec<String>>,
    }

    impl Cluster {
        fn new(uids: &[(&str, &str)]) -> Arc<Cluster> {
            Arc::new(Cluster {
                uids: Some(
                    uids.iter()
                        .map(|(pod, uid)| ((*pod).to_owned(), (*uid).to_owned()))
                        .collect(),
                ),
                asked: Mutex::new(Vec::new()),
            })
        }

        fn unreachable() -> Arc<Cluster> {
            Arc::new(Cluster {
                uids: None,
                asked: Mutex::new(Vec::new()),
            })
        }

        fn asked(&self) -> Vec<String> {
            locked(&self.asked).clone()
        }
    }

    impl HubPods for Cluster {
        fn uid_of<'a>(
            &'a self,
            namespace: &'a str,
            name: &'a str,
        ) -> openseat_exec::backend::BoxFuture<'a, Result<Option<String>, String>> {
            let pod = format!("{namespace}/{name}");
            locked(&self.asked).push(pod.clone());
            let answer = match &self.uids {
                Some(uids) => Ok(uids.get(&pod).cloned()),
                None => Err("the API did not answer".to_owned()),
            };
            Box::pin(async move { answer })
        }
    }

    fn place(name: &str, uid: &str) -> PodPlace {
        PodPlace {
            namespace: "hub".to_owned(),
            name: name.to_owned(),
            uid: uid.to_owned(),
        }
    }

    fn facts(own: Option<PodPlace>, cluster: &Arc<Cluster>) -> PodFacts {
        PodFacts {
            own,
            pods: Some(cluster.clone() as Arc<dyn HubPods>),
        }
    }

    async fn sqlite() -> (tempfile::TempDir, HubStore) {
        let dir = tempfile::tempdir().unwrap();
        let store: HubStore =
            openseat_store::sqlite::SqliteStore::open(&dir.path().join("hub.db"), 0)
                .await
                .unwrap()
                .into();
        (dir, store)
    }

    async fn record(store: &HubStore, member: &str, name: &str, uid: &str) {
        store
            .set_member_pod(&place(name, uid).row(member))
            .await
            .unwrap();
    }

    /// [6.1-G, M1] The pod facts count only once a fresh `get` of this
    /// Hub's own pod answered its own UID. A UID the cluster does not
    /// show (a manifest outside the chart, a pod deleted while its
    /// container runs on), no pod of the name, an API that does not
    /// answer, or no API at all: nothing is recorded or asked.
    #[tokio::test]
    async fn the_pod_facts_count_only_once_the_hubs_own_pod_is_checked() {
        let cluster = Cluster::new(&[("hub/openseat-0", "uid-real")]);
        let real = facts(Some(place("openseat-0", "uid-real")), &cluster);
        let checked = real.checked().await;
        assert!(checked.own.is_some() && checked.pods.is_some());
        assert_eq!(cluster.asked(), ["hub/openseat-0"]);
        for own in [
            place("openseat-0", "uid-forged"),
            place("openseat-1", "uid-real"),
        ] {
            let checked = facts(Some(own), &cluster).checked().await;
            assert!(checked.own.is_none() && checked.pods.is_none());
        }
        let away = Cluster::unreachable();
        let checked = facts(Some(place("openseat-0", "uid-real")), &away)
            .checked()
            .await;
        assert!(checked.own.is_none() && checked.pods.is_none());
        let no_api = PodFacts {
            own: Some(place("openseat-0", "uid-real")),
            pods: None,
        };
        assert!(no_api.checked().await.own.is_none());
        // No variables: nothing to check, and nothing asked.
        let before = cluster.asked().len();
        let none = facts(None, &cluster).checked().await;
        assert!(none.own.is_none() && none.pods.is_none());
        assert_eq!(cluster.asked().len(), before);
    }

    /// [6.1-G, L2] The cluster is asked about exactly the rows
    /// [`case_with`] can act on. A row that stopped cleanly with work
    /// running long ago (longer than the wait) and was not cleaned is
    /// succeeded however long ago it left: it is asked about, and its
    /// pod being gone makes the start its successor. A row that stopped
    /// in order, recently or not, and a silent row older than the wait
    /// are never used: never asked about.
    #[tokio::test]
    async fn the_cluster_is_asked_about_the_rows_a_start_can_act_on() {
        let (_dir, store) = sqlite().await;
        let other = HostMark {
            boot_id: "boot-b".into(),
            ..mark()
        };
        let mut left = ended(
            row("left-running", other.clone()),
            MemberState::Left,
            EndedWhy::StoppedRunning,
            0,
        );
        left.created_at = 0;
        let stopped_now = ended(
            row("stopped-now", other.clone()),
            MemberState::Left,
            EndedWhy::Stopped,
            NOW,
        );
        let stopped_long_ago = ended(
            row("stopped-long-ago", other.clone()),
            MemberState::Left,
            EndedWhy::Stopped,
            0,
        );
        let silent_long_ago = ended(
            row("silent-long-ago", other.clone()),
            MemberState::Gone,
            EndedWhy::Silent,
            0,
        );
        let rows: Vec<(Member, Option<Beat>)> =
            [left, stopped_now, stopped_long_ago, silent_long_ago]
                .into_iter()
                .map(|member| (member, None))
                .collect();
        for (member, _) in &rows {
            let name = format!("pod-{}", member.id);
            record(&store, member.id.as_str(), &name, "uid-old").await;
        }
        let cluster = Cluster::new(&[]);
        let pods = facts(Some(place("openseat-0", "uid-self")), &cluster);
        let gone = pods_gone(&store, &rows, &mark(), &pods, WAIT, NOW).await;
        assert_eq!(cluster.asked(), ["hub/pod-left-running"]);
        let gone: BTreeSet<NodeId> = gone.into_keys().collect();
        assert_eq!(
            case_with(&rows, &mark(), &gone, WAIT, NOW),
            StartCase::Succeed(NodeId("left-running".into()))
        );
        // Without the proof, the same rows are no succession.
        assert_eq!(
            case_with(&rows, &mark(), &BTreeSet::new(), WAIT, NOW),
            StartCase::New
        );
    }

    /// [6.1-G] A silent row within the wait whose pod is gone is taken
    /// back from by the pod proof (C100), as by the lock; a row whose
    /// recorded pod is this very pod (a container restarted in the same
    /// pod, a node rebooted under it) is not asked about: only the lock
    /// proves that one (C33 (a)).
    #[tokio::test]
    async fn a_silent_row_is_taken_back_by_the_pod_proof_and_this_pod_is_never_asked() {
        let (_dir, store) = sqlite().await;
        let other = HostMark {
            boot_id: "boot-b".into(),
            ..mark()
        };
        let silent = ended(
            row("silent", other.clone()),
            MemberState::Gone,
            EndedWhy::Silent,
            NOW - 1_000,
        );
        let rows = vec![(silent, None)];
        record(&store, "silent", "openseat-0", "uid-old").await;
        let cluster = Cluster::new(&[("hub/openseat-0", "uid-new")]);
        let pods = facts(Some(place("openseat-0", "uid-new")), &cluster);
        let gone = pods_gone(&store, &rows, &mark(), &pods, WAIT, NOW).await;
        let gone: BTreeSet<NodeId> = gone.into_keys().collect();
        assert_eq!(
            case_with(&rows, &mark(), &gone, WAIT, NOW),
            StartCase::TakeBack(vec![NodeId("silent".into())])
        );
        // The same pod's UID: not asked, and not gone.
        let active = row("same-pod", other);
        let rows = vec![(active, None)];
        record(&store, "same-pod", "openseat-0", "uid-new").await;
        let before = cluster.asked().len();
        let gone = pods_gone(&store, &rows, &mark(), &pods, WAIT, NOW).await;
        assert!(gone.is_empty());
        assert_eq!(cluster.asked().len(), before);
        assert_eq!(
            case_with(&rows, &mark(), &BTreeSet::new(), WAIT, NOW),
            StartCase::WaitThenJoin(NodeId("same-pod".into()))
        );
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
}
