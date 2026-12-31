//! Pods that are not instances (stage 6, piece 6.1-D3): a build's pod and
//! a maintenance pod, and what the kind keeps for them.
//!
//! Such a pod is made by the remote kind's machine as an instance's is
//! (§6): its row is written first, the admitted pod is compared with the
//! one that was sent before anything is pushed to it (C28), its agent is
//! connected to, and it is found again and swept by its labels. Its row
//! says what it is for (`build`, `maintenance`), and it is not listed as
//! an instance. Its command is its application's container's; the exit
//! is read from the cluster (C31), never from the pod.
//!
//! **A maintenance pod** (§5, C29, C40) is the one case where a pod does
//! the Hub's work on the volume: a file whose writer took the group's
//! rights away is removed by the agent's image run as that writer's user
//! id (`openseat-agent --maintain empty`), with that one directory
//! mounted, the network label `deny` and an empty environment. At most
//! [`MAINTENANCE_MOST`] run at once, and one per space. The same pod does
//! an environment's finishing checks when the agent of the build's pod
//! did not answer (C30).
//!
//! **A pod is gone when a fresh `get` shows it gone** (C18), by its name
//! and its UID, and not when its delete call returned: a pod in its grace,
//! or on a node that does not answer, still has its directories mounted
//! and may still write. [`Ctx::end`] deletes and then looks, for a bounded
//! time; until the pod is shown gone nothing it mounts is removed and the
//! user id it runs as is not given to anyone, and the caller is told.
//!
//! **Capacity** (C25, C37). The backend's `max_instances` and
//! `max_memory` count every pod of it that has a row: a build is one pod
//! of its size for as long as any of its pods may exist, and a
//! maintenance pod is one of its own unless it works for such a build.
//! The room is the Hub's ([`PodRoom`]), where instances and runs are
//! counted. The probe pods of the protections and the check pods of the
//! images (piece 6.1-D2) have no row and take no room: they are the
//! Hub's own, at most five probe pods and one check pod of a backend at
//! a time, for the minutes an establishment takes, and a backend that is
//! full must still be able to establish what its content runs under.
//! Nothing of this piece touches them: the sweep here goes by rows, the
//! removal of a space by the space's rows and label, and the healing by
//! the notes of builds; their directories (`envs/check-<id>`) and the
//! probes' marker at the volume's root are the probes' own to remove
//! and to keep ([`super::probes`]).
//!
//! **Locks, in the order they are taken.** A task that holds one of them
//! waits only for those after it, so no two tasks wait for each other:
//!
//! 1.  an environment's key ([`Work::key_lock`]);
//! 2.  a build slot of the Hub;
//! 3.  the space's gate ([`SpaceTurn`]), shared by everything that makes
//!     pods for the space (a build and what it leaves, the removal of an
//!     environment) and whole for `remove_space`, which so waits until
//!     no other call has a pod of the space and then owns every pod it
//!     ends. A build of the space that runs is told to end itself;
//! 4.  the space's one maintenance pod at a time;
//! 5.  one of the [`MAINTENANCE_MOST`] maintenance pods of the backend.
//!
//! Whoever holds 4 or 5 waits for nothing but its pod, within the pod's
//! time limit, so the four places always come free.

use super::files::{Removal, Volume};
use super::kind::OnCluster;
use super::pod::{Content, Mount, PodKind};
use crate::backend::{ExitReason, Status};
use crate::env::{BuildSettings, BuildSlots};
use crate::remote::cluster::{Expected, PodPlan, PodShape};
use crate::remote::machine::{Remote, reason, reason_of};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::paths::Layout;
use openseat_types::remote::{RemoteKind, RemoteState};
use openseat_types::settings::Network;
use openseat_types::spec::{InstanceMetadata, InstanceSpec, Limits};
use openseat_types::units::ByteSize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How many maintenance pods one backend runs at once.
pub const MAINTENANCE_MOST: usize = 4;

/// How long one maintenance pod may take.
pub const MAINTENANCE_LIMIT: Duration = Duration::from_secs(600);

/// How long a pod that was deleted is looked for until a fresh `get`
/// shows it gone (C18). A pod that is still there then stays the
/// housekeeping's to look for.
pub const GONE_WAIT: Duration = Duration::from_secs(120);

/// How long the agent of a build's pod has to finish an environment.
pub const FINISH_WAIT: Duration = Duration::from_secs(600);

/// What the finishing of an environment may take beyond `builds.timeout`:
/// the agent's checks, or a maintenance pod's, and the Hub's own reading
/// of the tree. The whole of a build, its pods' starts and its finishing
/// included, ends within `builds.timeout` and this.
pub const FINISH_ALLOWANCE: Duration = Duration::from_secs(600);

/// How old a claim of a build's user id that no note names is before the
/// housekeeping takes it for one a stopped Hub left: another Hub process
/// writes its note within moments of its claim.
pub const CLAIM_SETTLE: Duration = Duration::from_secs(120);

/// The memory and CPU of a maintenance pod's application container.
const MAINTENANCE_MEMORY: u64 = 64 * 1024 * 1024;
const MAINTENANCE_CPU_MILLIS: u64 = 100;

/// The memory and CPU of a build's pod where the Hub's settings give none.
const BUILD_MEMORY: u64 = 2 * 1024 * 1024 * 1024;
const BUILD_CPU_MILLIS: u64 = 1000;

/// How many writers' maintenance pods one removal starts at most.
const WRITERS_MOST: usize = 4;

/// How often a pod's end is looked for.
const LOOK_EVERY: Duration = Duration::from_millis(200);

pub(super) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The time limits of this piece: the named constants, which a test
/// shortens ([`Work::set_waits`]).
#[derive(Clone, Copy, Debug)]
pub struct Waits {
    /// [`GONE_WAIT`].
    pub gone: Duration,
    /// [`FINISH_WAIT`].
    pub finish: Duration,
    /// [`FINISH_ALLOWANCE`].
    pub finish_allowance: Duration,
    /// [`MAINTENANCE_LIMIT`].
    pub maintenance: Duration,
    /// [`CLAIM_SETTLE`].
    pub claim_settle: Duration,
    /// [`CHECK_POD_LIFE`](super::probes::CHECK_POD_LIFE): how long a
    /// check of another Hub process that has no pod now is taken to
    /// exist still.
    pub check_life: Duration,
    /// How long the note of a build or a removal of another Hub process
    /// is taken to be of a live call: `None` is the longest such a call
    /// lasts ([`Ctx::other_note_life`](super::tasks::Ctx)).
    pub other_note_life: Option<Duration>,
    /// [`NOTE_REFRESH`]: how often a build under way writes its note
    /// again, so that it stays younger than another process's limit.
    pub note_refresh: Duration,
}

/// How often a build under way writes its note again: its time on the
/// volume is the lease another Hub process reads (6.3-A).
pub const NOTE_REFRESH: Duration = Duration::from_secs(60);

impl Default for Waits {
    fn default() -> Self {
        Waits {
            gone: GONE_WAIT,
            finish: FINISH_WAIT,
            finish_allowance: FINISH_ALLOWANCE,
            maintenance: MAINTENANCE_LIMIT,
            claim_settle: CLAIM_SETTLE,
            check_life: super::probes::CHECK_POD_LIFE,
            other_note_life: None,
            note_refresh: NOTE_REFRESH,
        }
    }
}

/// Room on a backend for a pod that is not an instance (C25, C37): the
/// Hub counts it where it counts instances and runs, as one of
/// `max_instances` with its memory (the agent's is added by whoever
/// counts).
pub trait PodRoom: Send + Sync + 'static {
    /// Takes room for one pod of `memory` bytes on `backend`; `None`
    /// when either limit has none. The room is given back when the
    /// answer is dropped.
    fn take(&self, backend: &str, memory: u64) -> Option<Box<dyn Send + Sync>>;
    /// Counts a pod that exists already, whether or not there is room.
    fn count(&self, backend: &str, memory: u64) -> Box<dyn Send + Sync>;
}

/// Where the Hub puts its [`PodRoom`] once it has one: the backends are
/// made before what counts their capacity. Until then, and in a program
/// that counts nothing, every pod has room.
#[derive(Clone, Default)]
pub struct PodRooms(Arc<Mutex<Option<Arc<dyn PodRoom>>>>);

impl std::fmt::Debug for PodRooms {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PodRooms").finish_non_exhaustive()
    }
}

impl PodRooms {
    pub fn set(&self, room: Arc<dyn PodRoom>) {
        *lock(&self.0) = Some(room);
    }

    fn get(&self) -> Option<Arc<dyn PodRoom>> {
        lock(&self.0).clone()
    }
}

/// What everything that makes pods for one space shares (the locks 3 and
/// 4 of the module's order).
#[derive(Debug, Default)]
pub(super) struct SpaceTurn {
    /// Shared by every call that has pods of the space; whole for
    /// `remove_space`.
    pub(super) gate: Arc<tokio::sync::RwLock<()>>,
    /// One maintenance pod of the space at a time (C40).
    one: Arc<tokio::sync::Mutex<()>>,
    /// How many removals of the space wait or run: a build of the space
    /// ends itself while there is one.
    removing: AtomicUsize,
}

impl SpaceTurn {
    pub(super) fn is_being_removed(&self) -> bool {
        self.removing.load(Ordering::SeqCst) > 0
    }
}

struct Removing(Arc<SpaceTurn>);

impl Removing {
    fn new(turn: Arc<SpaceTurn>) -> Removing {
        turn.removing.fetch_add(1, Ordering::SeqCst);
        Removing(turn)
    }
}

impl Drop for Removing {
    fn drop(&mut self) {
        self.0.removing.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A point of a build or a removal at which a test stops the Hub, as a
/// crash does: nothing after it runs, and nothing is cleaned up.
#[cfg(feature = "host-pod")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crash {
    /// A build's user id is claimed, and its note is not written.
    AfterUidClaimed,
    /// A run's output was finished and moved aside (`left`), and not yet
    /// copied for the Hub.
    AfterOutputAside,
}

/// For tests: where a build stands still, as a process that is not
/// scheduled or a volume that stalls. The build adds a permit to the
/// first semaphore when it gets there and waits for one of the second.
#[cfg(feature = "host-pod")]
pub type Pause = Arc<(tokio::sync::Semaphore, tokio::sync::Semaphore)>;

/// For tests: the points of a build where it can be made to stand still.
#[cfg(feature = "host-pod")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PausePoint {
    /// Its tree finished and read, before the Hub writes the launch
    /// scripts into it.
    BeforeScripts,
    /// Before it writes its record.
    BeforeRecord,
}

/// What a test does at a point of the finishing, with the pod and the
/// tree.
#[cfg(feature = "host-pod")]
pub type Hook = Arc<dyn Fn(&InstanceId, &Path) + Send + Sync>;

/// Room that is kept on the backend: for one pod, or for a build.
struct Kept {
    pod: Option<InstanceId>,
    _room: Box<dyn Send + Sync>,
}

/// What the kind keeps for builds and for its work on the volume.
pub struct Work {
    pub(super) builds: BuildSettings,
    pub(super) slots: BuildSlots,
    pub(super) build_uids: (u32, u32),
    /// The memory in bytes and the CPU in thousandths of a build's pod.
    pub(super) build_sizes: (u64, u64),
    /// The claims of the build ids (C18), made at the first use: they
    /// are kept on the volume.
    pub(super) claims: std::sync::OnceLock<Arc<super::uids::UidClaims>>,
    pub(super) key_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    spaces: Mutex<HashMap<SpaceId, Arc<SpaceTurn>>>,
    maintenance: Arc<tokio::sync::Semaphore>,
    waits: Mutex<Waits>,
    rooms: PodRooms,
    /// The room taken for pods and builds that may still exist, by the
    /// pod's id or the build's key; with the pod, where it is one pod's.
    reserved: Mutex<BTreeMap<String, Kept>>,
    /// The pods of this piece that this process started and has not
    /// ended: the sweep of leftovers leaves them alone.
    live: Mutex<BTreeSet<InstanceId>>,
    /// Directories the node made that the Hub could not remove (C55).
    strays: Mutex<BTreeSet<String>>,
    /// Where the pods are host processes: the agent's program, which is a
    /// maintenance pod's command.
    pub(super) host_agent: Option<PathBuf>,
    /// The largest output a run hands over (`limits.output_size` and
    /// `limits.output_files`; piece 6.2-A).
    pub(super) output_limits: crate::runs::OutputLimits,
    /// The runs whose log this process brings to the run's log file, one
    /// copy at a time for each.
    pub(super) run_logs: Mutex<HashMap<openseat_types::id::RunId, Arc<tokio::sync::Mutex<()>>>>,
    /// The tests' stand-in for a writer that took the group's rights
    /// away: a removal of one of these paths is answered as denied for as
    /// long as the directory holds anything.
    #[cfg(any(test, feature = "host-pod"))]
    deny_full: Mutex<BTreeSet<PathBuf>>,
    /// The tests' stand-in for a directory the node made (C55): a host
    /// pod's agent is expected to report the task's mounts, which it
    /// never has, so the start fails as `backend.volume_mismatch`.
    #[cfg(feature = "host-pod")]
    host_expects_mounts: std::sync::atomic::AtomicBool,
    /// The tests' stand-in for an agent that does not answer `finish`.
    #[cfg(feature = "host-pod")]
    pub(super) agent_mute: std::sync::atomic::AtomicBool,
    #[cfg(feature = "host-pod")]
    crash: Mutex<Option<Crash>>,
    /// Called before the agent is asked to finish, and after it did.
    #[cfg(feature = "host-pod")]
    hooks: Mutex<(Option<Hook>, Option<Hook>)>,
    /// Where a build stands still, once.
    #[cfg(feature = "host-pod")]
    pauses: Mutex<Vec<(PausePoint, Pause)>>,
}

impl std::fmt::Debug for Work {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Work").finish_non_exhaustive()
    }
}

impl Work {
    pub fn new(builds: BuildSettings, slots: BuildSlots, build_uids: (u32, u32)) -> Work {
        Work {
            builds,
            slots,
            build_uids,
            build_sizes: (BUILD_MEMORY, BUILD_CPU_MILLIS),
            claims: std::sync::OnceLock::new(),
            key_locks: Mutex::default(),
            spaces: Mutex::default(),
            maintenance: Arc::new(tokio::sync::Semaphore::new(MAINTENANCE_MOST)),
            waits: Mutex::default(),
            rooms: PodRooms::default(),
            reserved: Mutex::default(),
            live: Mutex::default(),
            strays: Mutex::default(),
            host_agent: None,
            output_limits: crate::runs::OutputLimits::default(),
            run_logs: Mutex::default(),
            #[cfg(any(test, feature = "host-pod"))]
            deny_full: Mutex::default(),
            #[cfg(feature = "host-pod")]
            host_expects_mounts: std::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "host-pod")]
            agent_mute: std::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "host-pod")]
            crash: Mutex::default(),
            #[cfg(feature = "host-pod")]
            hooks: Mutex::default(),
            #[cfg(feature = "host-pod")]
            pauses: Mutex::default(),
        }
    }

    /// The claims of the build ids are `claims`, and the range is
    /// theirs: the backend's probe pods and check pods (piece 6.1-D2)
    /// take their ids from the same instance, so a build and a check
    /// never run as the same id (C18).
    pub(super) fn adopt_claims(&mut self, claims: Arc<super::uids::UidClaims>) {
        self.build_uids = claims.range();
        self.claims = std::sync::OnceLock::from(claims);
    }

    /// The same, counted in the Hub's room for pods (C25, C37).
    #[must_use]
    pub fn with_rooms(mut self, rooms: PodRooms) -> Work {
        self.rooms = rooms;
        self
    }

    /// The same, handing over a run's output within `limits`.
    #[must_use]
    pub fn with_output_limits(mut self, limits: crate::runs::OutputLimits) -> Work {
        self.output_limits = limits;
        self
    }

    /// Where the Hub's room for pods is put.
    pub fn rooms(&self) -> &PodRooms {
        &self.rooms
    }

    /// The same over the tests' cluster of host processes, whose
    /// maintenance pods run this agent.
    #[cfg(feature = "host-pod")]
    #[must_use]
    pub fn with_host_agent(mut self, agent: PathBuf) -> Work {
        self.host_agent = Some(agent);
        self
    }

    /// The time limits now.
    pub fn waits(&self) -> Waits {
        *lock(&self.waits)
    }

    /// For tests: other time limits.
    pub fn set_waits(&self, change: impl FnOnce(&mut Waits)) {
        change(&mut lock(&self.waits));
    }

    /// For tests: the Hub stops at `point`, once.
    #[cfg(feature = "host-pod")]
    pub fn crash_at(&self, point: Option<Crash>) {
        *lock(&self.crash) = point;
    }

    #[cfg(feature = "host-pod")]
    pub(super) fn crashes_at(&self, point: Crash) -> bool {
        let mut set = lock(&self.crash);
        if *set == Some(point) {
            *set = None;
            return true;
        }
        false
    }

    /// For tests: `hook` is called with the build's last pod and the
    /// tree before its agent is asked to finish.
    /// For tests: the next build stands still at `pause` when it gets to
    /// `point`.
    #[cfg(feature = "host-pod")]
    pub fn pause_at(&self, point: PausePoint, pause: Pause) {
        lock(&self.pauses).push((point, pause));
    }

    #[cfg(feature = "host-pod")]
    pub(super) async fn paused_at(&self, point: PausePoint) {
        let pause = {
            let mut pauses = lock(&self.pauses);
            pauses
                .iter()
                .position(|(at, _)| *at == point)
                .map(|i| pauses.remove(i).1)
        };
        if let Some(pause) = pause {
            pause.0.add_permits(1);
            if let Ok(permit) = pause.1.acquire().await {
                permit.forget();
            }
        }
    }

    /// For tests: the claims of the build ids, once a build took one.
    #[cfg(feature = "host-pod")]
    pub fn claims_handle(&self) -> Option<&Arc<super::uids::UidClaims>> {
        self.claims.get()
    }

    #[cfg(feature = "host-pod")]
    pub fn before_finish(&self, hook: Option<Hook>) {
        lock(&self.hooks).0 = hook;
    }

    /// For tests: `hook` is called after the agent finished the tree and
    /// before the Hub reads it.
    #[cfg(feature = "host-pod")]
    pub fn after_agent_finished(&self, hook: Option<Hook>) {
        lock(&self.hooks).1 = hook;
    }

    #[cfg(feature = "host-pod")]
    pub(super) fn hook(&self, after: bool, pod: &InstanceId, tree: &Path) {
        let hooks = lock(&self.hooks);
        let hook = if after {
            hooks.1.clone()
        } else {
            hooks.0.clone()
        };
        drop(hooks);
        if let Some(hook) = hook {
            hook(pod, tree);
        }
    }

    #[cfg(not(feature = "host-pod"))]
    pub(super) fn hook(&self, _after: bool, _pod: &InstanceId, _tree: &Path) {}

    /// Room for one pod (`pod`), or a build, of `memory` bytes on
    /// `backend`, kept under `name` until [`Work::release`]. `false`
    /// when the backend's limits have none.
    pub(super) fn reserve(
        &self,
        backend: &str,
        name: &str,
        pod: Option<&InstanceId>,
        memory: u64,
    ) -> bool {
        let Some(room) = self.rooms.get() else {
            return true;
        };
        let mut reserved = lock(&self.reserved);
        if reserved.contains_key(name) {
            return true;
        }
        match room.take(backend, memory) {
            Some(taken) => {
                reserved.insert(
                    name.to_owned(),
                    Kept {
                        pod: pod.cloned(),
                        _room: taken,
                    },
                );
                true
            }
            None => false,
        }
    }

    /// Counts a pod that exists already and has no room of its own yet.
    fn count(&self, backend: &str, pod: &InstanceId, memory: u64) {
        let Some(room) = self.rooms.get() else { return };
        lock(&self.reserved)
            .entry(pod.as_str().to_owned())
            .or_insert_with(|| Kept {
                pod: Some(pod.clone()),
                _room: room.count(backend, memory),
            });
    }

    /// The pods room is kept for that no call of this process holds.
    fn pods_left_with_room(&self) -> Vec<InstanceId> {
        let live = lock(&self.live);
        lock(&self.reserved)
            .values()
            .filter_map(|kept| kept.pod.clone())
            .filter(|pod| !live.contains(pod))
            .collect()
    }

    /// Whether room is kept under `name`.
    pub(super) fn holds_room(&self, name: &str) -> bool {
        lock(&self.reserved).contains_key(name)
    }

    pub(super) fn release(&self, name: &str) {
        let taken = lock(&self.reserved).remove(name);
        drop(taken);
    }

    pub(super) fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.key_locks)
            .entry(key.to_owned())
            .or_default()
            .clone()
    }

    /// The same, with these sizes for a build's pod (`builds.memory` and
    /// `builds.cpu`).
    #[must_use]
    pub fn with_build_sizes(mut self, memory_bytes: u64, cpu_millis: u64) -> Work {
        self.build_sizes = (memory_bytes.max(1), cpu_millis.max(1));
        self
    }

    pub(super) fn space(&self, space: SpaceId) -> Arc<SpaceTurn> {
        lock(&self.spaces).entry(space).or_default().clone()
    }

    /// The directories the node made and the Hub could not remove (C55).
    pub fn strays_left(&self) -> Vec<String> {
        lock(&self.strays).iter().cloned().collect()
    }

    /// For tests: a removal of `path` is answered as denied while the
    /// directory holds anything, as when a writer took the group's rights
    /// away: the Hub removes it only once a maintenance pod emptied it.
    #[cfg(any(test, feature = "host-pod"))]
    pub fn deny_removal_until_empty(&self, path: &Path) {
        lock(&self.deny_full).insert(path.to_path_buf());
    }

    /// For tests: whether the agent's answer to `finish` is taken as
    /// missing.
    #[cfg(feature = "host-pod")]
    pub fn mute_agent(&self, on: bool) {
        self.agent_mute
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// For tests: the agent of a host pod of this piece is expected to
    /// report the pod's mounts as the Hub made them. It reports none, so
    /// every such start fails as `backend.volume_mismatch`.
    #[cfg(feature = "host-pod")]
    pub fn expect_host_mounts(&self, on: bool) {
        self.host_expects_mounts.store(on, Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "host-pod"))]
    fn denied_by_test(&self, path: &Path) -> bool {
        let mut denied = lock(&self.deny_full);
        if !denied.contains(path) {
            return false;
        }
        let holds = std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some());
        if !holds {
            denied.remove(path);
        }
        holds
    }

    #[cfg(not(any(test, feature = "host-pod")))]
    fn denied_by_test(&self, _path: &Path) -> bool {
        false
    }
}

/// A pod that is not an instance.
#[derive(Clone)]
pub struct Task {
    pub kind: PodKind,
    pub space: SpaceId,
    /// The user id its containers run as.
    pub uid: u32,
    /// The application's image; empty for the agent's own.
    pub image: String,
    /// The id the image was examined with, which the pod's status must
    /// name (C58); `None` leaves it unchecked.
    pub image_id: Option<String>,
    pub command: Vec<String>,
    /// Pushed to it as an instance's environment is; a maintenance pod's
    /// is empty.
    pub env: BTreeMap<String, String>,
    pub workdir: PathBuf,
    /// The directories of the volume it has, each made by the Hub.
    pub mounts: Vec<Mount>,
    /// Its log's directory, one of `mounts`, if it has a log.
    pub log_dir: Option<PathBuf>,
    pub memory_bytes: u64,
    pub cpu_millis: u64,
    pub proxy_port: Option<u16>,
    /// What a run's pod has beside (piece 6.2-A); `None` for the pods of
    /// builds and maintenance.
    pub run: Option<RunPart>,
    /// What it is for, in its row and its annotation.
    pub purpose: String,
}

impl std::fmt::Debug for Task {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Every field is named, so that a new one is thought of here.
        let Self {
            kind,
            space,
            uid,
            image,
            image_id,
            command,
            env,
            workdir,
            mounts,
            log_dir,
            memory_bytes,
            cpu_millis,
            proxy_port,
            run,
            purpose,
        } = self;
        f.debug_struct("Task")
            .field("kind", kind)
            .field("space", space)
            .field("uid", uid)
            .field("image", image)
            .field("image_id", image_id)
            .field("command", command)
            .field("env", &openseat_types::spec::NamesOnly(env))
            .field("workdir", workdir)
            .field("mounts", mounts)
            .field("log_dir", log_dir)
            .field("memory_bytes", memory_bytes)
            .field("cpu_millis", cpu_millis)
            .field("proxy_port", proxy_port)
            .field("run", run)
            .field("purpose", purpose)
            .finish()
    }
}

/// What a run's pod is beside a task: the attempt's run, its version,
/// its network, and its backstop (C36, C59).
#[derive(Clone, Debug)]
pub struct RunPart {
    pub run_id: openseat_types::id::RunId,
    pub version: VersionId,
    pub network_open: bool,
    /// `activeDeadlineSeconds`: the run's time limit, the start timeout
    /// and a minute.
    pub active_deadline_seconds: u64,
    /// The pod's runtime directory, where pods are host processes.
    pub run_dir: PathBuf,
}

/// A pod of this piece that a call of this process started. While it is
/// held, the sweep of leftovers leaves the pod alone; a call that went
/// away drops it, and the next sweep ends the pod.
#[derive(Debug)]
pub struct Held<'a> {
    work: &'a Work,
    pub id: InstanceId,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        lock(&self.work.live).remove(&self.id);
    }
}

/// How a pod's application ended, as the cluster reports it (C31).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskEnd {
    Exited(i32),
    /// Killed by a signal, or for its memory.
    Killed(String),
    /// Not ended at its time limit.
    TimedOut,
}

/// What a pod of this piece needs of the backend.
pub struct Ctx<'a> {
    pub(super) remote: &'a Remote,
    pub(super) layout: &'a Layout,
    pub(super) work: &'a Work,
    /// The cluster's side; `None` where the pods are host processes.
    pub(super) on: Option<&'a OnCluster>,
    /// The protections and the images (piece 6.1-D2), where they are
    /// established.
    pub(super) examiner: Option<&'a super::protect::Examiner>,
    /// The units with a relayed Hub socket: a run's pod has one when the
    /// Hub gave it a place (stage 2b §5).
    pub(super) relays: Option<&'a crate::remote::hub_socket::HubSocketRelays>,
    /// Whether the pods' agents hold the moving deadline (piece 6.3-B).
    pub(super) holding: &'a super::deadline::Holding,
}

fn refused(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeRefused, message.into())
}

fn unavailable(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeUnavailable, message.into())
}

pub(super) fn at_capacity(what: &str) -> Error {
    Error::new(
        ErrorCode::NodeAtCapacity,
        format!(
            "the backend has no room for {what}: its `max_instances` or `max_memory` is \
             reached by its instances, builds and runs"
        ),
    )
}

/// A maintenance pod that ended and is not deleted yet: its caller reads
/// what it left, and ends it ([`Ctx::end`]).
pub struct Maintained<'a> {
    pub pod: Held<'a>,
    /// The application's exit status.
    pub status: i32,
    _one: tokio::sync::OwnedMutexGuard<()>,
    _place: tokio::sync::OwnedSemaphorePermit,
}

impl Ctx<'_> {
    /// The volume as the Hub has it: its own user, and the group of the
    /// data directory.
    pub fn volume(&self) -> Result<Volume> {
        let root = self.layout.data_dir();
        let (hub_uid, group) = match self.on {
            Some(on) => (on.hub_uid, on.cluster.settings().volume_group),
            None => {
                use std::os::unix::fs::MetadataExt;
                let group = std::fs::metadata(root)
                    .map_err(|e| {
                        unavailable(format!("the data directory cannot be looked at: {e}"))
                    })?
                    .gid();
                (rustix::process::getuid().as_raw(), group)
            }
        };
        Ok(Volume::new(root, hub_uid, group))
    }

    /// An error of the volume in the words of this kind, with no path of
    /// the Hub in what may reach a user.
    pub fn volume_error(&self, what: &str, e: &std::io::Error) -> Error {
        let message =
            super::kind::without_volume_paths(&format!("{what}: {e}"), self.layout.data_dir());
        if openseat_types::shared::files::is_stuck(e) {
            unavailable(message)
        } else {
            refused(message)
        }
    }

    /// The log file `file` of the volume, read by opening it again for
    /// each look, no link followed (C29).
    pub fn read_log(&self, file: &Path, from: u64, follow: bool) -> Result<crate::logs::LogStream> {
        let (Some(dir), Some(name)) = (file.parent(), file.file_name().and_then(|n| n.to_str()))
        else {
            return Err(refused("a log has no such place"));
        };
        Ok(self.volume()?.read_log(dir, name, from, follow))
    }

    /// Makes a directory of the volume before a pod mounts it (C55).
    pub async fn make_dir(&self, path: &Path) -> Result<()> {
        self.volume()?
            .make_dir(path)
            .await
            .map_err(|e| self.volume_error("a directory of the volume cannot be made", &e))
    }

    /// Whether a user id is one a pod may run as: in `space_uids` or in
    /// `build_uids` (C18). Host processes run as the Hub's user only.
    fn may_run_as(&self, uid: u32) -> bool {
        match self.on {
            Some(on) => {
                let within = |(first, last): (u32, u32)| (first..=last).contains(&uid);
                within(on.space_uids) || within(self.work.build_uids)
            }
            // The tests' host processes all run as the Hub's user; a
            // build id a test configured is a name only.
            None => uid == rustix::process::getuid().as_raw() || self.names_only(uid),
        }
    }

    /// Whether `uid` is a build id where pods are host processes: it is
    /// claimed and recorded as on a cluster, and no process runs as it.
    fn names_only(&self, uid: u32) -> bool {
        let (first, last) = self.work.build_uids;
        self.on.is_none() && (first, last) != (0, 0) && (first..=last).contains(&uid)
    }

    /// The claims of this backend's build ids.
    pub(super) fn claims(&self) -> &super::uids::UidClaims {
        let claims = self.work.claims.get_or_init(|| {
            let claims = super::uids::UidClaims::new(
                self.layout.data_dir().join(super::build::RECORDS_DIR),
                self.work.build_uids,
            );
            // Made here only for a backend without an examiner: the
            // tests' host pods, a Hub's (6.3-A, C71 (2)).
            claims.keeps_lock();
            Arc::new(claims)
        });
        // Changes follow this member's hold (piece 6.1-G); set once.
        claims.fence_by(self.remote.holders().clone());
        claims
    }

    /// Whether builds take their user ids by claims here: on a cluster,
    /// and where a test gave host pods a range.
    pub(super) fn claims_ids(&self) -> bool {
        self.on.is_some() || self.work.build_uids != (0, 0)
    }

    /// C18: whether a fresh look shows no pod of this backend running as
    /// `uid`: no open row holds it, and the cluster's complete list has
    /// no pod of it, one that is being deleted included. A list that is
    /// not complete shows nothing, and neither does one with a pod that
    /// does not state its user id.
    pub(super) async fn uid_unused(&self, uid: u32) -> Result<bool> {
        let cfg = self.remote.config();
        let rows = self.remote.records().list(Some(&cfg.backend), true).await?;
        if rows.iter().any(|row| row.uid == i64::from(uid)) {
            return Ok(false);
        }
        let listed = self
            .remote
            .cluster()
            .list(&cfg.installation, &cfg.backend)
            .await
            .map_err(|e| unavailable(e.to_string()))?;
        super::mapping::uid_shown_unused(&listed, uid).map_err(unavailable)
    }

    fn plan(&self, spec: &InstanceSpec, task: &Task) -> Result<PodPlan> {
        let id = &spec.instance_id;
        let Some(on) = self.on else {
            let mut plan = host_plan(self.layout, spec)?;
            if let Some(dir) = &task.log_dir {
                plan.log_dir.clone_from(dir);
            }
            if let Some(run) = &task.run {
                plan.run_dir.clone_from(&run.run_dir);
            }
            if self.names_only(task.uid) {
                plan.uid = task.uid;
                plan.shape.uid = task.uid;
            }
            #[cfg(feature = "host-pod")]
            if self.work.host_expects_mounts.load(Ordering::SeqCst) {
                let volume = self.volume()?;
                plan.expected.mounts = Some(
                    task.mounts
                        .iter()
                        .map(|mount| crate::remote::cluster::ExpectedMount {
                            path: mount.path().to_string_lossy().into_owned(),
                            owner_uid: volume.hub_uid(),
                            owner_gid: volume.group(),
                            mode: super::kind::DIR_MODE,
                        })
                        .collect(),
                );
            }
            return Ok(plan);
        };
        let settings = on.cluster.settings();
        // C55: every directory the pod mounts is the Hub's own making,
        // and the agent must report each as it is here.
        let mut expected = Vec::with_capacity(task.mounts.len());
        for mount in &task.mounts {
            let made = super::kind::made_by_the_hub(
                self.layout.data_dir(),
                mount.path(),
                on.hub_uid,
                settings.volume_group,
            )
            .map_err(|not| {
                tracing::warn!("a {} pod is not made: {}", task.kind.label(), not.detail);
                refused(format!(
                    "the directory `{}` of the volume {}",
                    mount.sub_path(),
                    not.said
                ))
            })?;
            expected.push(made);
        }
        let profile = settings.apparmor_profile.as_str();
        let content = Content {
            kind: task.kind,
            space: task.space.to_string(),
            version: task
                .run
                .as_ref()
                .map(|r| r.version.to_string())
                .unwrap_or_default(),
            network_open: task.run.as_ref().is_some_and(|r| r.network_open),
            spec_hash: task.purpose.clone(),
            image: if task.image.is_empty() {
                settings.agent_image.clone()
            } else {
                task.image.clone()
            },
            memory_bytes: task.memory_bytes,
            cpu_millis: task.cpu_millis.max(1),
            mounts: task.mounts.clone(),
            proxy_port: task.proxy_port,
            active_deadline_seconds: task.run.as_ref().map(|r| r.active_deadline_seconds),
        };
        let mut expected = Expected {
            uid: Some(task.uid),
            gid: Some(settings.volume_group),
            architecture: Some(super::kind::reported_architecture(&settings.architecture)),
            readonly_root: Some(true),
            no_new_privs: Some(true),
            cap_eff: Some(super::kind::NO_CAPABILITIES.to_owned()),
            apparmor: (profile != super::pod::RUNTIME_DEFAULT).then(|| profile.to_owned()),
            // C58: a build's pod reports the image its check pod showed.
            image_id: task.image_id.clone(),
            mounts: Some(expected),
            ..Expected::default()
        };
        // C49 (5): the label and the mode an instance's pod must report
        // are a build's and a maintenance pod's too.
        if let Some(examiner) = self.examiner {
            // C58: the digests that name its image, for a status that
            // names it by a tag.
            if expected.image_id.is_some() {
                expected.image_digests = examiner.images.digests_of(&task.image);
            }
            examiner
                .expect_label(&mut expected)
                .map_err(|why| unavailable(format!("{}: {why}", reason::RUNTIME_UNAVAILABLE)))?;
        }
        Ok(PodPlan {
            name: String::new(),
            instance_id: id.to_string(),
            labels: BTreeMap::new(),
            nonce: String::new(),
            installation: String::new(),
            authorities: Vec::new(),
            uid: task.uid,
            command: task.command.clone(),
            workdir: task.workdir.clone(),
            app_socket: shared_dir_and_socket(self.layout, id, task.run.as_ref()).1,
            hub_socket: None,
            run_dir: shared_dir_and_socket(self.layout, id, task.run.as_ref()).0,
            log_dir: task.log_dir.clone().unwrap_or_default(),
            shape: PodShape {
                containers: Vec::new(),
                volumes: Vec::new(),
                uid: task.uid,
                fixed: BTreeMap::new(),
            },
            expected,
            content: Some(Arc::new(content)),
        })
    }

    /// Makes the pod of a task and waits for its application's first
    /// word. On a failure the machine has deleted the pod and closed its
    /// row. The pod takes room of its own on the backend (C37).
    pub async fn start(&self, task: &Task) -> Result<Held<'_>> {
        self.start_with(InstanceId::new(), task, false).await
    }

    /// [`Ctx::start`] for a pod whose id the caller chose, to name its
    /// log's directory and to note it before it is made. `covered`: the
    /// caller holds room for it (a build's, for each of its pods).
    pub async fn start_with(&self, id: InstanceId, task: &Task, covered: bool) -> Result<Held<'_>> {
        if !self.may_run_as(task.uid) {
            return Err(refused(format!(
                "a pod is never run as the user id {}: it is in neither `space_uids` nor \
                 `build_uids`",
                task.uid
            )));
        }
        let kind = match task.kind {
            PodKind::Build => RemoteKind::Build,
            PodKind::Run => RemoteKind::Run,
            _ => RemoteKind::Maintenance,
        };
        let mut spec = spec_of(&id, task);
        let mut plan = self.plan(&spec, task)?;
        // A run's Hub socket, where the Hub gave the run a relayed place.
        if task.kind == PodKind::Run
            && let Some(relays) = self.relays
        {
            relays.give(&mut spec, &mut plan);
        }
        let mounted = mounted_paths(&plan);
        let backend = self.remote.config().backend.clone();
        // Held before its room is taken: the sweep gives back the room
        // of a pod that no call holds and that is shown gone.
        lock(&self.work.live).insert(id.clone());
        let held = Held {
            work: self.work,
            id: id.clone(),
        };
        if !covered
            && !self
                .work
                .reserve(&backend, id.as_str(), Some(&id), task.memory_bytes)
        {
            return Err(at_capacity(&format!("a {} pod", task.kind.label())));
        }
        let run_id = task.run.as_ref().map(|r| r.run_id);
        match self.remote.start_with_run(kind, run_id, &spec, plan).await {
            Ok(()) => {
                if task.kind == PodKind::Run
                    && let Some(relays) = self.relays
                {
                    relays.begin(&id);
                }
                Ok(held)
            }
            Err(mut error) => {
                // A test's crash: the Hub is gone, and cleans nothing up.
                #[cfg(feature = "host-pod")]
                if self.remote.has_crashed() {
                    return Err(error);
                }
                // Whatever the start left is the machine's to end.
                let _ = self.remote.stop(&id, Duration::ZERO).await;
                if matches!(self.remote.shown_gone(&id).await, Ok(true)) {
                    self.work.release(id.as_str());
                } else if kind == RemoteKind::Maintenance {
                    // Still there: counted by itself until the sweep
                    // sees it gone, whatever covered it.
                    self.work.count(&backend, &id, task.memory_bytes);
                }
                // C55: a directory the node made for a pod that is now
                // deleted.
                if reason_of(error.code) == Some(reason::VOLUME_MISMATCH) {
                    self.remove_strays(&mounted).await;
                }
                error.message =
                    super::kind::without_volume_paths(&error.message, self.layout.data_dir());
                Err(error)
            }
        }
    }

    /// Waits for the application's end, as the cluster reports it (C31),
    /// until `deadline`. A pod that is gone is an error.
    pub async fn wait(&self, id: &InstanceId, deadline: tokio::time::Instant) -> Result<TaskEnd> {
        loop {
            match self.remote.status(id).await {
                Ok(Status::Exited { code, reason }) => {
                    return match reason {
                        ExitReason::Lost => {
                            Err(unavailable("the pod is gone before its end was read"))
                        }
                        ExitReason::OomKilled => {
                            Ok(TaskEnd::Killed("it used more than its memory".to_owned()))
                        }
                        ExitReason::Signalled(n) => {
                            Ok(TaskEnd::Killed(format!("it was ended by signal {n}")))
                        }
                        _ => Ok(TaskEnd::Exited(code.unwrap_or(1))),
                    };
                }
                Ok(_) => {}
                Err(e) if e.code == ErrorCode::InstanceLost => return Err(e),
                // The cluster does not answer now: asked again.
                Err(_) => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(TaskEnd::TimedOut);
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
    }

    /// Deletes the pod, closes its row, and looks until a fresh `get`
    /// shows the pod gone (C18), for at most [`GONE_WAIT`]. An error
    /// says the pod may still be there: nothing it mounts may be removed
    /// and its user id is not free. Safe to repeat, also for a pod whose
    /// row is closed or was never written.
    pub async fn end(&self, id: &InstanceId) -> Result<()> {
        self.remote.stop(id, Duration::ZERO).await?;
        self.gone(id).await
    }

    /// Looks until the pod is shown gone, for at most [`GONE_WAIT`].
    async fn gone(&self, id: &InstanceId) -> Result<()> {
        let until = tokio::time::Instant::now() + self.work.waits().gone;
        loop {
            let last = match self.remote.shown_gone(id).await {
                Ok(true) => {
                    self.work.release(id.as_str());
                    return Ok(());
                }
                Ok(false) => None,
                Err(e) => Some(e.message),
            };
            if tokio::time::Instant::now() >= until {
                self.count_left(id).await;
                return Err(crate::error::busy(
                    "a deleted pod",
                    match last {
                        Some(why) => format!(
                            "a pod was deleted and is not shown gone: the cluster does not \
                             answer ({why}). What it mounts stays, and its user id is held, \
                             until it is"
                        ),
                        None => "a pod was deleted and the cluster still has it. What it \
                                 mounts stays, and its user id is held, until a look shows it \
                                 gone"
                            .to_owned(),
                    },
                ));
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
    }

    /// A maintenance pod that was deleted and is not shown gone is
    /// counted on the backend by itself, where the room of a build
    /// covered it: the build's room is not kept for it, and the sweep
    /// gives its own back once it is gone. A build's pod is named by
    /// the build's note, whose room stays until the pod is gone.
    async fn count_left(&self, id: &InstanceId) {
        let cfg = self.remote.config();
        if let Ok(Some(row)) = self.remote.records().get(id).await
            && row.backend == cfg.backend
            && row.kind == RemoteKind::Maintenance
        {
            self.work.count(&cfg.backend, id, MAINTENANCE_MEMORY);
        }
    }

    /// Ends the pods of this piece that no call of this process holds:
    /// what a Hub that stopped part way left. Their rows say what they
    /// are; an instance's row is never touched here. One that is not
    /// shown gone at once is counted on the backend until it is: every
    /// sweep looks again at each pod room is kept for that no call
    /// holds, its row closed or not, and gives the room back once a
    /// fresh `get` shows the pod gone. A `get` that fails shows nothing.
    pub async fn sweep(&self) -> Result<()> {
        let cfg = self.remote.config();
        let rows = self.remote.records().list(Some(&cfg.backend), true).await?;
        for row in rows {
            let ours = matches!(row.kind, RemoteKind::Build | RemoteKind::Maintenance)
                && row.state != RemoteState::Closed
                && !lock(&self.work.live).contains(&row.id);
            if ours {
                let _ = self.remote.stop(&row.id, Duration::ZERO).await;
                if matches!(self.remote.shown_gone(&row.id).await, Ok(true)) {
                    self.work.release(row.id.as_str());
                } else {
                    let memory = match row.kind {
                        RemoteKind::Build => self.work.build_sizes.0,
                        _ => MAINTENANCE_MEMORY,
                    };
                    self.work.count(&cfg.backend, &row.id, memory);
                }
            }
        }
        for pod in self.work.pods_left_with_room() {
            if matches!(self.remote.shown_gone(&pod).await, Ok(true)) {
                self.work.release(pod.as_str());
            }
        }
        Ok(())
    }

    /// The housekeeping of this piece: the pods a stopped Hub left are
    /// ended ([`Ctx::sweep`]); what its builds and removals left is put
    /// right from their notes, each whose key no call holds; and a claim
    /// of a build's user id that no note names is given back once no pod
    /// runs as it (C18).
    pub async fn housekeeping(&self) -> Result<()> {
        self.sweep().await?;
        self.heal_notes().await;
        self.free_claims().await;
        Ok(())
    }

    /// One maintenance pod: `words` after `--maintain`, as `uid`, with
    /// `mount` as its one directory, run to its end within `until` and
    /// the pod's own time limit, and **not deleted**: the caller reads
    /// what it left and ends it. At most [`MAINTENANCE_MOST`] at once,
    /// and one for the space; the caller holds the space's gate.
    /// `covered`: the caller holds room on the backend for it.
    pub async fn maintain_held(
        &self,
        space: SpaceId,
        uid: u32,
        mount: Mount,
        words: &[String],
        until: Option<tokio::time::Instant>,
        covered: bool,
    ) -> Result<Maintained<'_>> {
        self.maintain_as(InstanceId::new(), space, uid, mount, words, until, covered)
            .await
    }

    /// [`Ctx::maintain_held`] for a pod whose id the caller chose, to
    /// look for the pod after a failure.
    #[allow(clippy::too_many_arguments)]
    async fn maintain_as(
        &self,
        id: InstanceId,
        space: SpaceId,
        uid: u32,
        mount: Mount,
        words: &[String],
        until: Option<tokio::time::Instant>,
        covered: bool,
    ) -> Result<Maintained<'_>> {
        let now = tokio::time::Instant::now();
        let limit = now + self.work.waits().maintenance;
        let until = until.map_or(limit, |until| until.min(limit));
        let late = || {
            crate::error::busy(
                "maintenance",
                "a maintenance pod did not end within its time limit",
            )
        };
        let turn = self.work.space(space);
        let places = self.work.maintenance.clone();
        let taken = tokio::time::timeout_at(until, async {
            let one = turn.one.clone().lock_owned().await;
            let place = places.acquire_owned().await;
            (one, place)
        })
        .await
        .map_err(|_| late())?;
        let (one, place) = taken;
        let place = place.map_err(|_| unavailable("the Hub is shutting down"))?;
        let agent = match self.on {
            Some(on) => on.cluster.settings().layout.agent.clone(),
            None => self
                .work
                .host_agent
                .as_ref()
                .and_then(|p| p.to_str())
                .ok_or_else(|| unavailable("the agent's program is not known"))?
                .to_owned(),
        };
        let mut command = vec![
            agent,
            openseat_agent::maintain::MAINTAIN_ARGUMENT.to_owned(),
        ];
        command.extend(words.iter().cloned());
        let task = Task {
            kind: PodKind::Maintenance,
            space,
            uid,
            image: String::new(),
            image_id: None,
            command,
            env: BTreeMap::new(),
            workdir: mount.path().to_path_buf(),
            mounts: vec![mount],
            log_dir: None,
            memory_bytes: MAINTENANCE_MEMORY,
            cpu_millis: MAINTENANCE_CPU_MILLIS,
            proxy_port: None,
            run: None,
            purpose: "maintenance".to_owned(),
        };
        let pod = match tokio::time::timeout_at(until, self.start_with(id.clone(), &task, covered))
            .await
        {
            Ok(started) => started?,
            Err(_) => {
                // The start was given up part way: what it made is ended.
                let _ = self.end(&id).await;
                return Err(late());
            }
        };
        let end = match self.wait(&pod.id, until).await {
            Ok(TaskEnd::Exited(code)) => Ok(code),
            Ok(TaskEnd::Killed(why)) => {
                Err(refused(format!("a maintenance pod did not end: {why}")))
            }
            Ok(TaskEnd::TimedOut) => Err(late()),
            Err(e) => Err(e),
        };
        match end {
            Ok(status) => Ok(Maintained {
                pod,
                status,
                _one: one,
                _place: place,
            }),
            Err(error) => {
                let _ = self.end(&pod.id).await;
                Err(error)
            }
        }
    }

    /// Removes the tree at `path`, a directory a pod may mount as
    /// `mount`. The Hub removes it itself; where a writer took the
    /// group's rights away, a maintenance pod empties it as that writer
    /// (`writer`, an id the caller holds, or whoever owns what is in
    /// it), and the Hub removes it then. A writer that is a build's id
    /// is claimed for the pod's time: a pod never runs as an id another
    /// build holds (C18). The caller holds the space's gate; `covered`
    /// says that it holds room on the backend for the pods.
    pub async fn remove_dir(
        &self,
        space: SpaceId,
        path: &Path,
        mount: &Mount,
        writer: Option<u32>,
        covered: bool,
    ) -> Result<()> {
        let volume = self.volume()?;
        let remove = || async {
            if self.work.denied_by_test(path) {
                return Ok(Removal::Denied("denied by the test".to_owned()));
            }
            volume
                .remove_tree(path)
                .await
                .map_err(|e| self.volume_error("a directory of the volume cannot be removed", &e))
        };
        let why = match remove().await? {
            Removal::Gone => return Ok(()),
            Removal::Denied(why) => why,
        };
        tracing::info!(
            space = %space,
            "the Hub may not remove `{}` ({why}): a maintenance pod empties it as its writer",
            mount.sub_path()
        );
        let mut writers: Vec<u32> = writer.into_iter().collect();
        let found = volume
            .writers(path)
            .await
            .map_err(|e| self.volume_error("a directory of the volume cannot be read", &e))?;
        for uid in found {
            if !writers.contains(&uid) {
                writers.push(uid);
            }
        }
        writers.retain(|uid| self.may_run_as(*uid));
        writers.truncate(WRITERS_MOST);
        if writers.is_empty() {
            return Err(refused(format!(
                "`{}` holds what the Hub may not remove, and its writer is no user id of \
                 `space_uids` or `build_uids`: the operator removes it",
                mount.sub_path()
            )));
        }
        let words = [
            openseat_agent::maintain::EMPTY.to_owned(),
            path.to_string_lossy().into_owned(),
        ];
        let mut last = None;
        for uid in writers {
            // A build's id that the caller does not hold is taken for
            // this pod, or left alone while another build holds it. It
            // is held, and its claim kept fresh, while the pod is made
            // and run, up to the look below (6.3-A, C71 (2)): no process
            // frees it meanwhile, also before the pod is listed.
            let claimed = Some(uid) != writer && self.claims_ids() && self.claims().contains(uid);
            let mut emptying = None;
            if claimed {
                let taken = self
                    .claims()
                    .take_for_emptying(uid, mount.sub_path())
                    .await
                    .map_err(|e| self.volume_error("the claim of a build's user id", &e))?;
                if let Some(taken) = taken {
                    emptying = Some(taken);
                } else {
                    last = Some(crate::error::busy(
                        "builds",
                        format!(
                            "`{}` holds files of the user id {uid}, which a build holds now",
                            mount.sub_path()
                        ),
                    ));
                    continue;
                }
            }
            let pod = InstanceId::new();
            let ran = match self
                .maintain_as(
                    pod.clone(),
                    space,
                    uid,
                    mount.clone(),
                    &words,
                    None,
                    covered,
                )
                .await
            {
                Ok(done) => self.end(&done.pod.id).await.map(|()| done.status),
                Err(e) => Err(e),
            };
            match ran {
                Ok(0) => {}
                Ok(code) => {
                    last = Some(refused(format!(
                        "a maintenance pod could not empty `{}` (status {code})",
                        mount.sub_path()
                    )))
                }
                Err(e) => {
                    // C18: a pod that is not shown gone may still write
                    // into the tree, which stays; its user id stays held.
                    if !matches!(self.remote.shown_gone(&pod).await, Ok(true)) {
                        return Err(e);
                    }
                    last = Some(e);
                }
            }
            // Given back only when no pod runs as it; otherwise the
            // housekeeping gives it back. The hold ends here either way,
            // which is safe: every give, this process's housekeeping and
            // another's alike, needs a complete list that shows no pod
            // running as the id (C18), and another process's waits besides
            // until the claim is 15 minutes old.
            if let Some(held) = emptying.take()
                && matches!(self.uid_unused(uid).await, Ok(true))
            {
                let _ = self.claims().give(uid, held.holder()).await;
            }
            if remove().await? == Removal::Gone {
                return Ok(());
            }
        }
        Err(last.unwrap_or_else(|| {
            refused(format!(
                "`{}` could not be removed, also after a maintenance pod emptied it",
                mount.sub_path()
            ))
        }))
    }

    /// Looks until one complete list of the cluster shows no pod of the
    /// space: none of `names` (the pods of its rows) and none with the
    /// space's label, one that is being deleted included. At most
    /// [`GONE_WAIT`].
    async fn space_pods_gone(&self, space: SpaceId, names: &BTreeSet<String>) -> Result<()> {
        let cfg = self.remote.config();
        let label = space.to_string();
        let until = tokio::time::Instant::now() + self.work.waits().gone;
        loop {
            let why = match self
                .remote
                .cluster()
                .list(&cfg.installation, &cfg.backend)
                .await
            {
                Ok(listed) if listed.complete => {
                    let left = listed.pods.iter().any(|pod| {
                        names.contains(&pod.name)
                            || pod.labels.get(super::pod::LABEL_SPACE) == Some(&label)
                    });
                    if !left {
                        return Ok(());
                    }
                    "the cluster still has a pod of the space".to_owned()
                }
                Ok(_) => "the cluster's list of pods is not complete".to_owned(),
                Err(e) => e.to_string(),
            };
            if tokio::time::Instant::now() >= until {
                return Err(crate::error::busy(
                    "a deleted pod",
                    format!(
                        "the space's pods were deleted and are not shown gone ({why}); its \
                         directories stay until they are"
                    ),
                ));
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
    }

    /// `prepare_space`: the space's data directory, made by the Hub
    /// before any pod mounts it.
    pub async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        let turn = self.work.space(space);
        let _shared = turn.gate.clone().read_owned().await;
        let data = self.layout.space_data(space);
        self.make_dir(&data).await?;
        Ok(data)
    }

    /// `remove_space`: the space's pods, then its data directory, then
    /// the directory that held it. Whether the directories are the
    /// space's is the caller's to know from its rows (C40); who owns the
    /// files proves nothing on this volume. Safe to repeat.
    ///
    /// It has the space's gate whole: a build of the space that runs is
    /// told to end itself and is waited for, and so is any other call
    /// with a pod of the space, so every pod ended here is nobody's work
    /// under way. Each is shown gone before anything is removed (C18).
    pub async fn remove_space(&self, space: SpaceId) -> Result<()> {
        let turn = self.work.space(space);
        let _removing = Removing::new(turn.clone());
        let _whole = turn.gate.clone().write_owned().await;
        // Its pods first: nothing may write while its data is removed.
        let cfg = self.remote.config();
        let rows = self
            .remote
            .records()
            .list(Some(&cfg.backend), false)
            .await?;
        let mut names = BTreeSet::new();
        for row in rows.iter().filter(|r| r.space_id == space) {
            if matches!(row.kind, RemoteKind::Run) {
                continue;
            }
            if row.state != RemoteState::Closed {
                self.remote.stop(&row.id, Duration::ZERO).await?;
            }
            // A closed row's pod too: closed says that it was deleted,
            // not that it is gone.
            names.insert(crate::remote::cluster::pod_name(row.id.as_str()));
        }
        self.space_pods_gone(space, &names).await?;
        for row in rows.iter().filter(|r| r.space_id == space) {
            self.work.release(row.id.as_str());
        }
        let data = self.layout.space_data(space);
        let name = space.to_string();
        let mount = Mount::space_data(&name, &data);
        let writer = match self.on {
            Some(on) => match on.records.container_uid(space).await {
                Ok(uid) => uid,
                Err(e) if e.code == ErrorCode::RequestNotFound => None,
                Err(e) => return Err(e),
            },
            None => Some(rustix::process::getuid().as_raw()),
        };
        self.remove_dir(space, &data, &mount, writer, false).await?;
        let volume = self.volume()?;
        if let Some(parent) = data.parent() {
            match volume.remove_tree(parent).await {
                Ok(Removal::Gone) => {}
                Ok(Removal::Denied(why)) => {
                    return Err(refused(super::kind::without_volume_paths(
                        &format!("the space's directory cannot be removed: {why}"),
                        self.layout.data_dir(),
                    )));
                }
                Err(e) => {
                    return Err(self.volume_error("the space's directory cannot be removed", &e));
                }
            }
        }
        Ok(())
    }

    /// C55, after a start that failed as `backend.volume_mismatch`: the
    /// pod is deleted, and a directory at one of its mounts that the Hub
    /// did not make is one the node made for it. It is removed; one that
    /// cannot be removed is kept in [`Work::strays_left`] and logged, and
    /// is never mounted: every later start refuses it.
    pub async fn remove_strays(&self, mounted: &[PathBuf]) {
        let Ok(volume) = self.volume() else { return };
        for path in mounted {
            // Only a directory of the volume, and never the volume.
            if path == self.layout.data_dir() || !path.starts_with(self.layout.data_dir()) {
                continue;
            }
            let shown = path
                .strip_prefix(self.layout.data_dir())
                .unwrap_or(path)
                .display()
                .to_string();
            match volume.remove_stray(path).await {
                Ok(true) => {
                    lock(&self.work.strays).remove(&shown);
                    tracing::warn!(
                        "the directory `{shown}` of the volume was not made by the Hub (the \
                         node made it for a pod whose directory was missing); the pod is \
                         deleted and the directory removed"
                    );
                }
                Ok(false) => {}
                Err(e) => {
                    lock(&self.work.strays).insert(shown.clone());
                    tracing::error!(
                        "the directory `{shown}` of the volume was not made by the Hub and \
                         cannot be removed ({e}); no pod mounts it until the operator has \
                         removed it"
                    );
                }
            }
        }
    }
}

/// The machine's part of a task: who it is for, and what is pushed to
/// it.
fn spec_of(id: &InstanceId, task: &Task) -> InstanceSpec {
    let version = task.run.as_ref().map_or_else(VersionId::new, |r| r.version);
    InstanceSpec {
        instance_id: id.clone(),
        space_id: task.space,
        version_id: version,
        command: task.command.clone(),
        env: task.env.clone(),
        workdir: task.workdir.clone(),
        bundle_path: PathBuf::new(),
        env_path: PathBuf::new(),
        interpreter_path: PathBuf::new(),
        space_data_path: PathBuf::new(),
        limits: Limits {
            cpu: task.cpu_millis as f64 / 1000.0,
            memory: ByteSize::from_bytes(task.memory_bytes),
            pids: 0,
        },
        network: if task.run.as_ref().is_some_and(|r| r.network_open) {
            Network::Allow
        } else {
            Network::Deny
        },
        metadata: InstanceMetadata {
            instance_id: id.clone(),
            space_id: task.space,
            version_id: version,
            spec_hash: task.purpose.clone(),
            started_at: now_ms(),
            user_id: None,
        },
        image: None,
        volumes: Vec::new(),
    }
}

/// The directories a plan mounts: those of its content, and those its
/// agent must report.
pub fn mounted_paths(plan: &PodPlan) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = plan
        .content
        .as_deref()
        .map(|c| c.mounts.iter().map(|m| m.path().to_path_buf()).collect())
        .unwrap_or_default();
    for mount in plan.expected.mounts.iter().flatten() {
        let path = PathBuf::from(&mount.path);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The shared directory of a task's pod (the agent's and the launcher's
/// `emptyDir`) and the application's socket, which must be inside it
/// ([`super::pod::build`]): an instance's runtime directory, or a run's.
/// The cluster showed every run refused as `backend.forbidden` ("the
/// application's socket is not in the shared directory") while a run's
/// pod had its own directory and an instance's socket.
fn shared_dir_and_socket(
    layout: &Layout,
    id: &InstanceId,
    run: Option<&RunPart>,
) -> (PathBuf, PathBuf) {
    match run {
        Some(run) => (
            run.run_dir.clone(),
            run.run_dir.join(openseat_types::paths::SOCKET_NAME),
        ),
        None => (layout.instance_run_dir(id), layout.instance_socket(id)),
    }
}

#[cfg(feature = "host-pod")]
fn host_plan(layout: &Layout, spec: &InstanceSpec) -> Result<PodPlan> {
    Ok(crate::host_pod::pod_plan(layout, spec))
}

#[cfg(not(feature = "host-pod"))]
fn host_plan(_layout: &Layout, _spec: &InstanceSpec) -> Result<PodPlan> {
    Err(unavailable("this backend has no cluster to make a pod in"))
}

/// For the kind's tests, which have a backend on a cluster nobody asks:
/// a build's pod and a maintenance pod are planned with their own
/// directories and are pods the builder accepts; a user id of neither
/// range is never run.
#[cfg(test)]
pub(super) async fn check_planned_pods(
    ctx: &Ctx<'_>,
    cluster: &dyn crate::remote::cluster::Cluster,
    space: SpaceId,
) {
    use super::pod::{LABEL_KIND, LABEL_NETWORK};
    let on = ctx.on.expect("a cluster");
    let pod_of = |id: &InstanceId, task: &Task| {
        let mut plan = ctx.plan(&spec_of(id, task), task).expect("a plan");
        plan.name = crate::remote::cluster::pod_name(id.as_str());
        plan.nonce = "0".repeat(32);
        plan.installation = "inst".to_owned();
        (cluster.planned(&plan).expect("a pod"), plan)
    };
    let subs = |plan: &PodPlan| -> Vec<String> {
        let content = plan.content.as_deref().unwrap();
        content
            .mounts
            .iter()
            .map(|m| m.sub_path().to_owned())
            .collect()
    };

    // A build's pod: the tree under its build name and its log, as a
    // build's user id, with the proxy's port and no network.
    let key = "a".repeat(64);
    let env_dir = ctx.layout.environment(&format!("{key}.7"));
    let id = InstanceId::new();
    let log_dir = ctx.layout.build_logs().join(id.as_str());
    ctx.make_dir(&env_dir).await.unwrap();
    ctx.make_dir(&log_dir).await.unwrap();
    let (first_build, _) = ctx.work.build_uids;
    let image = on.images[0].reference.clone();
    let build = Task {
        kind: PodKind::Build,
        space,
        uid: first_build,
        image: image.clone(),
        image_id: None,
        command: vec!["/usr/bin/uv".to_owned(), "venv".to_owned()],
        env: BTreeMap::new(),
        workdir: PathBuf::from("/tmp"),
        mounts: vec![
            Mount::environment_build(&key, "7", &env_dir),
            Mount::build_log(id.as_str(), &log_dir),
        ],
        log_dir: Some(log_dir.clone()),
        memory_bytes: 1 << 30,
        cpu_millis: 500,
        proxy_port: Some(3128),
        run: None,
        purpose: "build b".to_owned(),
    };
    let (pod, plan) = pod_of(&id, &build);
    assert_eq!(pod["metadata"]["labels"][LABEL_KIND], "build");
    assert_eq!(pod["metadata"]["labels"][LABEL_NETWORK], "deny");
    assert_eq!(pod["spec"]["securityContext"]["runAsUser"], first_build);
    assert_eq!(
        subs(&plan),
        vec![format!("envs/{key}.7"), format!("logs/builds/{id}")]
    );
    assert_eq!(plan.expected.uid, Some(first_build));
    assert_eq!(plan.expected.mounts.as_ref().unwrap().len(), 2);
    let text = pod.to_string();
    assert!(text.contains("--proxy-port"), "{text}");
    assert!(text.contains(&image), "{text}");
    assert!(
        !text.contains("bundles/"),
        "a build's pod has no bundle: {text}"
    );

    // A maintenance pod: the agent's image, one directory, as the
    // writer's user id, no proxy.
    let data = ctx.layout.space_data(space);
    ctx.make_dir(&data).await.unwrap();
    let (first_space, _) = on.space_uids;
    let maintenance = Task {
        kind: PodKind::Maintenance,
        space,
        uid: first_space,
        image: String::new(),
        image_id: None,
        command: vec![
            on.cluster.settings().layout.agent.clone(),
            openseat_agent::maintain::MAINTAIN_ARGUMENT.to_owned(),
            openseat_agent::maintain::EMPTY.to_owned(),
            data.to_string_lossy().into_owned(),
        ],
        env: BTreeMap::new(),
        workdir: data.clone(),
        mounts: vec![Mount::space_data(&space.to_string(), &data)],
        log_dir: None,
        memory_bytes: MAINTENANCE_MEMORY,
        cpu_millis: MAINTENANCE_CPU_MILLIS,
        proxy_port: None,
        run: None,
        purpose: "maintenance".to_owned(),
    };
    let id = InstanceId::new();
    let (pod, plan) = pod_of(&id, &maintenance);
    assert_eq!(pod["metadata"]["labels"][LABEL_KIND], "maintenance");
    assert_eq!(pod["metadata"]["labels"][LABEL_NETWORK], "deny");
    assert_eq!(pod["spec"]["securityContext"]["runAsUser"], first_space);
    assert_eq!(subs(&plan), vec![format!("spaces/{space}/data")]);
    let text = pod.to_string();
    assert!(!text.contains("--proxy-port"), "{text}");
    assert!(!text.contains(&image), "only the agent's image: {text}");
    assert!(
        !text.contains("secretKeyRef") && !text.contains("\"secret\""),
        "{text}"
    );

    // A directory the Hub did not make is no mount of such a pod.
    let mut missing = maintenance.clone();
    let other = SpaceId::new();
    let gone = ctx.layout.space_data(other);
    missing.mounts = vec![Mount::space_data(&other.to_string(), &gone)];
    let error = ctx.plan(&spec_of(&id, &missing), &missing).unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendRuntimeRefused, "{error}");
    assert!(
        !error
            .message
            .contains(ctx.layout.data_dir().to_str().unwrap()),
        "{error}"
    );

    // Neither the Hub's user id nor any outside the two ranges is run.
    for uid in [on.hub_uid, 0, 99_999] {
        let mut other = maintenance.clone();
        other.uid = uid;
        let error = ctx.start(&other).await.unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::BackendRuntimeRefused,
            "{uid}: {error}"
        );
    }

    // A directory the Hub may not remove whose writer is of neither
    // range: no pod is run as that user, and the operator is told. The
    // file's owner is read from the volume itself.
    if !rustix::process::getuid().is_root() {
        eprintln!("skipped: only root can make a file of another user");
        return;
    }
    let file = data.join("of-nobody-we-run");
    std::fs::write(&file, b"x").unwrap();
    let nobody = rustix::fs::Uid::from_raw(99_999);
    rustix::fs::chown(&file, Some(nobody), None).unwrap();
    ctx.work.deny_removal_until_empty(&data);
    let mount = Mount::space_data(&space.to_string(), &data);
    let error = ctx
        .remove_dir(space, &data, &mount, None, false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendRuntimeRefused, "{error}");
    assert!(error.message.contains("the operator removes it"), "{error}");
    assert!(file.exists());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pod's task is made from a run's spec, and prints its environment as
    /// the spec does.
    #[test]
    fn a_task_prints_the_names_of_its_variables_and_no_value() {
        let task = Task {
            kind: PodKind::Run,
            space: SpaceId::new(),
            uid: 1,
            image: String::new(),
            image_id: None,
            command: Vec::new(),
            env: BTreeMap::from([("DB_URL".to_owned(), "opened-secret".to_owned())]),
            workdir: PathBuf::from("/tmp"),
            mounts: Vec::new(),
            log_dir: None,
            memory_bytes: 1,
            cpu_millis: 1,
            proxy_port: None,
            run: None,
            purpose: "run".to_owned(),
        };
        let text = format!("{task:?} {task:#?}");
        assert!(text.contains("DB_URL"), "{text}");
        assert!(!text.contains("opened-"), "{text}");
    }

    /// The application's socket of every pod is inside its shared
    /// directory, a run's as an instance's, so that the pod is built.
    #[test]
    fn the_socket_of_a_runs_pod_is_in_its_shared_directory() {
        let layout = Layout::new(PathBuf::from("/data"), PathBuf::from("/run/openseat"));
        let id = InstanceId::new();
        let run = RunPart {
            run_id: openseat_types::id::RunId::new(),
            version: openseat_types::id::VersionId::new(),
            network_open: false,
            active_deadline_seconds: 300,
            run_dir: layout.run_run_dir(&id),
        };
        for part in [None, Some(&run)] {
            let (shared, socket) = shared_dir_and_socket(&layout, &id, part);
            assert!(
                socket.starts_with(&shared) && socket != shared,
                "{socket:?} is not in {shared:?}"
            );
        }
        assert_eq!(
            shared_dir_and_socket(&layout, &id, Some(&run)).0,
            run.run_dir
        );
    }
}
