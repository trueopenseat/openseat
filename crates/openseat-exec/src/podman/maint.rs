//! Maintenance containers (C90, C94, C116): the file work the Hub cannot
//! do in the runtime's trees.
//!
//! Files written by a space's id belong to a subordinate id the Hub
//! cannot touch, and the Hub's own files to a user the runtime's namespace
//! does not map. Where the `systemd` kind asks the helper, this kind starts
//! a maintenance container: `shim maint` as its only process, as id 0 of
//! the runtime's mapping (the runtime user) with exactly the four
//! capabilities `CHOWN`, `DAC_OVERRIDE`, `FOWNER` and `FSETID`, no
//! network, from the image the caller names (the shim needs nothing of
//! it). Its create body (`spec::create_body`) has, in this order:
//!
//! 1.  the shim, read-only, at `/usr/lib/openseat/shim`;
//! 2.  each root of the kind's trees (`/var/lib/openseat-podman`,
//!     `/run/openseat-ctr`) covered by a fresh, empty, read-only memory
//!     file system ([`spec::root_mask`], C116(1));
//! 3.  one tree ([`Tree`]): a category directory (C116(2)), one directory
//!     under `data`, or one runtime directory, read-write unless the
//!     operation only reads it;
//! 4.  at most one operation directory ([`OpDir`]), read-write when
//!     maintenance writes the archive, read-only when it reads it;
//! 5.  `/tmp`, memory-backed.
//!
//! Each mount is at the same path inside as outside, so the shim's
//! arguments name the host's paths. [`Maint::run`] makes the container,
//! initialises it (`init`: Podman completes it, but does not start it),
//! compares it with its plan (`inspect` and [`drift::differences`],
//! C118(2), C120(1), C123(1)): a difference deletes it and fails the
//! operation; then starts it, waits for it within a time limit and deletes
//! it.
//!
//! **What is left is bounded (C116(3), C120(2), C122(5)).** A container
//! that cannot be deleted is [`MaintError::LeftOver`] and counted. The
//! containers counted as left and those of operations under way are
//! counted together against [`MAX_LEFT_OVER`]: an operation is admitted
//! only while fewer than eight are counted so, and otherwise answers
//! [`MaintError::Busy`] with nothing created. Every operation under way
//! may end as a leftover, so at most eight are ever left, also for
//! operations admitted at the same time, and at most eight run. A tree
//! whose container may still run (its start, wait or delete did not
//! answer) is busy, for every operation on it or on a tree inside or
//! around it, until that container is gone. [`Maint::remove_left_over`]
//! removes leftovers by label, at the Hub's start and in housekeeping
//! (4.3-F calls it); what it removes is no longer counted, and what it
//! cannot remove is counted and, when it may still run, keeps the trees it
//! mounts busy, also after a restart. An operation whose future is dropped
//! after its create counts its container in the same way.
//!
//! The eight come out of the entry's reserve of [`CONTAINER_RESERVE`] (32)
//! containers, which 4.3-D counts against C116(3)'s 936; the other
//! [`OTHER_RESERVE`] (24) are for the probes and self-tests, which 4.3-F
//! keeps within that number.
//!
//! **What its callers hold.** A category directory (`data`, `data/spaces`,
//! `data/bundles`, `data/runs`) holds the trees of every space, and
//! running instances write beneath it; maintenance on a category touches
//! only the one name it is given. Maintenance on a space's, a run's or a
//! build's own tree runs only while the caller holds that space, run or
//! build, so that no other container has that tree mounted; the functions
//! of [`crate::podman::trees`] and the crossings say which they need.
//!
//! **The end of a maintenance container.** Its exit status is Podman's
//! answer to `wait` (0 done; 1 refused or failed; 2 not understood; for
//! the operations [`MaintOp::HasDir`] and [`MaintOp::IsEmpty`], 0 and 1
//! are answers). The shim's `maint` mode writes no exit record, and with
//! the log driver `none` what it writes to standard error is not kept: a
//! refusal shows only as status 1. If a record is ever read for a
//! maintenance container, it is the shim's own (C118(1)) only while no
//! other container runs with the tree it mounts: the container runs no
//! content, but a category directory holds what running instances write
//! (C120(6)). A record read from an instance's or a run's directory is a
//! claim of the space: see [`claims`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use openseat_shim::Limits;
use openseat_shim::exit::{self, ExitRecord};
use openseat_types::id::SpaceId;

use crate::podman::api::{ApiError, Client, Info};
use crate::podman::drift::{self, Difference, ServiceLimits};
use crate::podman::spec::{
    self, Category, ContainerPlan, DATA_ROOT, HUB_LABEL, ImageEnv, MAINT_CAPABILITIES, Mount, Net,
    RUN_ROOT, Role,
};
use crate::podman::transfer::{self, OpDir, Transfer, TransferError};

/// The label that holds a maintenance container's operation.
pub const OP_LABEL: &str = "openseat.maint";

/// The runtime user's own id inside a container: maintenance runs as it.
pub const RUNTIME_ID: u32 = 0;

/// The longest name of an entry maintenance makes or removes: a space's,
/// a key's, a run's or an instance's id.
pub const MAX_NAME: usize = 128;

/// The most maintenance containers the kind may have left and under way
/// together (C120(2), C122(5)): while this many are counted, a new
/// operation is [`MaintError::Busy`]. Enforced by `Maint`'s admission.
pub const MAX_LEFT_OVER: usize = 8;

/// The containers an entry keeps in reserve beside its instances, runs
/// and builds (C116(3), C122(5)): what the configuration's check (4.3-D)
/// counts against the 936 of [`spec::MAX_LISTED_CONTAINERS`].
pub const CONTAINER_RESERVE: usize = 32;

/// The part of [`CONTAINER_RESERVE`] that is not maintenance's: the probe
/// and self-test containers 4.3-F runs, which it keeps at most this many
/// at once.
pub const OTHER_RESERVE: usize = CONTAINER_RESERVE - MAX_LEFT_OVER;

const _: () = assert!(MAX_LEFT_OVER + OTHER_RESERVE == CONTAINER_RESERVE);

/// What the comparison of a maintenance container needs of the runtime:
/// its `info` answer, its service's hard limits, and whether the host has
/// the set-up (its `containers.conf` gives every container the canary
/// annotation), as 4.3-F reads them for every other container
/// ([`drift::differences`]).
#[derive(Clone, Debug)]
pub struct Runtime {
    pub info: Info,
    pub service: ServiceLimits,
    /// The host has the set-up: 4.3-F knows it from the set-up's record
    /// ([`openseat_types::podman::SETUP_FILE`]) at the kind's start.
    pub setup: bool,
}

/// The image a maintenance container is made from and its `PATH` and
/// `LANG`: the first usable image of the backend's (the shim needs
/// nothing of it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintImage {
    pub id: String,
    pub env: ImageEnv,
}

/// The limits of every maintenance container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaintLimits {
    pub memory_bytes: u64,
    /// Microseconds of CPU per 100 ms.
    pub cpu_quota: u64,
    pub pids: u64,
    /// The size of `/tmp`, which the shim does not use.
    pub tmp_bytes: u64,
}

impl Default for MaintLimits {
    /// 256 MiB of memory, one CPU, 16 processes, 1 MiB of `/tmp`: the shim
    /// runs one process and copies through fixed buffers.
    fn default() -> Self {
        MaintLimits {
            memory_bytes: 256 << 20,
            cpu_quota: spec::CPU_PERIOD,
            pids: 16,
            tmp_bytes: 1 << 20,
        }
    }
}

/// The one tree a maintenance container mounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tree {
    /// A category directory, or `data` itself (C116(2)).
    Category(Category),
    /// `data/spaces/<space>`: a space's data.
    Space(SpaceId),
    /// `data/bundles/<space>`: every bundle of a space.
    Bundles(SpaceId),
    /// `data/bundles/<space>/<bundle>`: one bundle.
    Bundle(SpaceId, String),
    /// `data/envs/<key>`: one environment.
    Env(String),
    /// `data/runs/<run>`: a run's two trees.
    Run(String),
    /// `data/runs/<run>/work` (`output` false) or `.../output` (true).
    RunTree(String, bool),
    /// `<RUN_ROOT>/i/<id>`: an instance's or a run's runtime directory.
    RunDir(String),
    /// `<DATA_ROOT>/transfer/<op-…>`: an operation directory the Hub could
    /// not empty, handed to maintenance by the housekeeping (C122(6)).
    OpDir(String),
}

/// Whether `name` can be one entry's name: letters, digits, `_`, `-` and
/// `.`, not starting with `.`, at most [`MAX_NAME`] bytes.
pub fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

impl Tree {
    /// The tree's path, the same inside the container as outside.
    pub fn path(&self) -> PathBuf {
        let data = |rest: String| PathBuf::from(format!("{DATA_ROOT}/data/{rest}"));
        match self {
            Tree::Category(category) => PathBuf::from(category.path()),
            Tree::Space(space) => data(format!("spaces/{space}")),
            Tree::Bundles(space) => data(format!("bundles/{space}")),
            Tree::Bundle(space, bundle) => data(format!("bundles/{space}/{bundle}")),
            Tree::Env(key) => data(format!("envs/{key}")),
            Tree::Run(run) => data(format!("runs/{run}")),
            Tree::RunTree(run, output) => data(format!(
                "runs/{run}/{}",
                if *output { "output" } else { "work" }
            )),
            Tree::RunDir(id) => PathBuf::from(format!("{RUN_ROOT}/i/{id}")),
            Tree::OpDir(name) => PathBuf::from(format!("{DATA_ROOT}/transfer/{name}")),
        }
    }

    fn names(&self) -> Vec<&str> {
        match self {
            Tree::Category(_) | Tree::Space(_) | Tree::Bundles(_) => Vec::new(),
            Tree::Bundle(_, bundle) => vec![bundle],
            Tree::Env(name)
            | Tree::Run(name)
            | Tree::RunTree(name, _)
            | Tree::RunDir(name)
            | Tree::OpDir(name) => vec![name],
        }
    }
}

/// What maintenance does in its tree: one operation of `shim maint`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaintOp {
    /// Makes the directory `name` in the tree, owned by the container-side
    /// `uid` and `gid`, with `mode` (at most 0777).
    Mkdir {
        name: String,
        uid: u32,
        gid: u32,
        mode: u32,
    },
    /// Removes `name` in the tree and what it holds, without following a
    /// link; a name that is not there is not an error.
    Remove { name: String },
    /// Whether `name` in the tree is a directory (not a link) with exactly
    /// the container-side owner `uid`, group `gid` and `mode`: status 0
    /// yes, 1 no (something else, or another owner or mode), 3 nothing is
    /// there. The tree is mounted read-only.
    HasDir {
        name: String,
        uid: u32,
        gid: u32,
        mode: u32,
    },
    /// Whether the tree has no entry: status 0 empty, 1 not. Read-only.
    IsEmpty,
    /// Removes every entry of the tree and leaves the tree (C94).
    Clear,
    /// Checks an environment its build wrote and makes it the runtime
    /// user's and read-only; on a refusal removes it.
    FinishBuild,
    /// Writes the tree as the operation directory's archive. The tree is
    /// mounted read-only, the operation directory read-write.
    Pack { limits: Limits },
    /// Unpacks the operation directory's archive into the tree, which must
    /// be empty, giving every entry to `uid` and `gid`. The operation
    /// directory is mounted read-only.
    Unpack { uid: u32, gid: u32, limits: Limits },
}

impl MaintOp {
    /// The operation's word, as `shim maint` takes it and as the label
    /// [`OP_LABEL`] holds it.
    pub fn word(&self) -> &'static str {
        match self {
            MaintOp::Mkdir { .. } => "mkdir",
            MaintOp::Remove { .. } => "remove",
            MaintOp::HasDir { .. } => "check-dir",
            MaintOp::IsEmpty => "empty",
            MaintOp::Clear => "clear",
            MaintOp::FinishBuild => "finish-build",
            MaintOp::Pack { .. } => "pack",
            MaintOp::Unpack { .. } => "unpack",
        }
    }

    /// Whether the tree is mounted writable.
    pub fn writes_tree(&self) -> bool {
        !matches!(
            self,
            MaintOp::HasDir { .. } | MaintOp::IsEmpty | MaintOp::Pack { .. }
        )
    }

    /// Whether the operation needs an operation directory, and whether it
    /// writes there: `Some(true)` for `Pack`, `Some(false)` for `Unpack`.
    pub fn op_dir(&self) -> Option<bool> {
        match self {
            MaintOp::Pack { .. } => Some(true),
            MaintOp::Unpack { .. } => Some(false),
            _ => None,
        }
    }
}

fn limit_args(limits: &Limits) -> Vec<String> {
    vec![
        "--max-bytes".into(),
        limits.max_bytes.to_string(),
        "--max-entries".into(),
        limits.max_entries.to_string(),
        "--max-depth".into(),
        limits.max_depth.to_string(),
    ]
}

/// The shim's arguments for `op` on `tree`, `maint` first.
pub fn shim_args(
    op: &MaintOp,
    tree: &Tree,
    op_dir: Option<&OpDir>,
) -> Result<Vec<String>, MaintError> {
    let tree_path = tree.path().to_string_lossy().into_owned();
    let entry = |name: &str| -> Result<String, MaintError> {
        if is_name(name) {
            Ok(format!("{tree_path}/{name}"))
        } else {
            Err(MaintError::Plan(format!(
                "`{}` is not a name maintenance makes or removes",
                name.escape_debug()
            )))
        }
    };
    let archive = || -> Result<String, MaintError> {
        op_dir
            .map(|op| op.archive_path().to_string_lossy().into_owned())
            .ok_or_else(|| {
                MaintError::Plan(format!(
                    "`maint {}` needs an operation directory",
                    op.word()
                ))
            })
    };
    let mut args = vec!["maint".to_owned(), op.word().to_owned()];
    match op {
        MaintOp::Mkdir {
            name,
            uid,
            gid,
            mode,
        }
        | MaintOp::HasDir {
            name,
            uid,
            gid,
            mode,
        } => {
            if *mode > 0o777 {
                return Err(MaintError::Plan(format!(
                    "the mode {mode:o} has more than the permission bits"
                )));
            }
            args.extend([
                entry(name)?,
                uid.to_string(),
                gid.to_string(),
                format!("{mode:04o}"),
            ]);
        }
        MaintOp::Remove { name } => {
            entry(name)?;
            args.extend([tree_path, name.clone()]);
        }
        MaintOp::IsEmpty | MaintOp::Clear | MaintOp::FinishBuild => args.push(tree_path),
        MaintOp::Pack { limits } => {
            args.extend([tree_path, archive()?]);
            args.extend(limit_args(limits));
        }
        MaintOp::Unpack { uid, gid, limits } => {
            args.extend([archive()?, tree_path, uid.to_string(), gid.to_string()]);
            args.extend(limit_args(limits));
        }
    }
    if op.op_dir().is_none() && op_dir.is_some() {
        return Err(MaintError::Plan(format!(
            "`maint {}` mounts no operation directory",
            op.word()
        )));
    }
    Ok(args)
}

/// Why maintenance did not end with a status.
#[derive(Debug)]
pub enum MaintError {
    /// The operation or its tree was refused before anything was sent.
    Plan(String),
    /// Nothing was created, and may be tried again later (C120(2)): too
    /// many maintenance containers are left or under way
    /// ([`MAX_LEFT_OVER`] together), or a
    /// container that may still run has this tree, or one inside or
    /// around it, mounted. Housekeeping's [`Maint::remove_left_over`]
    /// ends it.
    Busy(String),
    /// A call failed; the container was never made or has been deleted.
    Api(ApiError),
    /// The container the runtime made is not the one planned (C118(2),
    /// C120(1)): it was deleted before it started.
    Differs {
        name: String,
        differences: Vec<Difference>,
    },
    /// The container did not end within its time limit; it was deleted.
    TimedOut { name: String, limit: Duration },
    /// A container may be left: it could not be deleted. It is counted
    /// (C120(2)) until [`Maint::remove_left_over`] removes it, at the
    /// Hub's start or in housekeeping, and counts against the cap of
    /// containers of the entry (C116(3)). `status` is how it ended, when
    /// it did; `may_run` when its start, wait or delete did not answer, so
    /// that it may still run: its tree is busy until it is gone.
    LeftOver {
        name: String,
        status: Option<i32>,
        may_run: bool,
        message: String,
    },
    /// The shim ended with a status the operation does not accept.
    Failed {
        op: &'static str,
        tree: PathBuf,
        status: i32,
    },
    /// The Hub's side of a crossing failed (the operation directory or
    /// its archive).
    Transfer(TransferError),
    /// A tree the caller named is there but is not the one it said
    /// (C122(7)): `tree` is not the space's id's (another owner or mode),
    /// so it was not removed.
    NotOwned { tree: PathBuf, uid: u32 },
    /// The operation directory could not be removed after a crossing
    /// (C120(3), C120(6)): it is kept, counted ([`Transfer::kept`]) and
    /// removed by the next [`Transfer::clean`]. `after` is how the
    /// crossing itself failed, if it did.
    OpDirKept {
        dir: PathBuf,
        why: String,
        after: Option<Box<MaintError>>,
    },
}

impl MaintError {
    /// Whether the same operation may succeed when tried again later,
    /// without anything changed by the caller: [`MaintError::Busy`].
    pub fn is_busy(&self) -> bool {
        matches!(self, MaintError::Busy(_))
    }
}

impl fmt::Display for MaintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MaintError::Plan(why) => write!(f, "maintenance was not started: {why}"),
            MaintError::Busy(why) => write!(f, "maintenance is busy, try again later: {why}"),
            MaintError::Api(e) => write!(f, "maintenance failed: {e}"),
            MaintError::Differs { name, differences } => write!(
                f,
                "the maintenance container `{name}` is not the one planned, and was deleted \
                 before it started: {}",
                differences
                    .iter()
                    .map(Difference::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            MaintError::TimedOut { name, limit } => write!(
                f,
                "the maintenance container `{name}` did not end within {} s and was deleted",
                limit.as_secs()
            ),
            MaintError::LeftOver { name, message, .. } => write!(
                f,
                "the maintenance container `{name}` may be left: {message}; it is removed by \
                 the housekeeping or at the Hub's next start"
            ),
            MaintError::Failed { op, tree, status } => write!(
                f,
                "`shim maint {op}` on {} ended with status {status} ({})",
                tree.display(),
                match status {
                    1 => "refused or failed",
                    2 => "not understood, or the tree could not be opened",
                    _ => "not the shim's own status",
                }
            ),
            MaintError::Transfer(e) => write!(f, "{e}"),
            MaintError::NotOwned { tree, uid } => write!(
                f,
                "{} is not the space's (container-side id {uid}, mode 0700): another id's tree is \
                 never removed for this space",
                tree.display()
            ),
            MaintError::OpDirKept { dir, why, after } => {
                if let Some(after) = after {
                    write!(f, "{after}; and ")?;
                }
                write!(
                    f,
                    "the operation directory {} could not be removed ({why}): it is kept until \
                     the transfer directory is next cleaned",
                    dir.display()
                )
            }
        }
    }
}

impl std::error::Error for MaintError {}

impl From<TransferError> for MaintError {
    fn from(e: TransferError) -> Self {
        MaintError::Transfer(e)
    }
}

/// A container this Hub could not delete.
#[derive(Clone, Debug)]
struct Left {
    /// Its id, when known.
    id: Option<String>,
    /// The trees it mounts, while it may still run; empty when it cannot.
    busy: Vec<PathBuf>,
}

/// What maintenance keeps between operations.
#[derive(Debug, Default)]
struct State {
    /// By name.
    left: BTreeMap<String, Left>,
    /// The names of the containers of operations under way.
    running: BTreeSet<String>,
}

/// Whether one of two trees is the other or inside it.
fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Runs blocking file work on a thread for it, never on the runtime's
/// (C120(3)).
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, MaintError> {
    tokio::task::spawn_blocking(work).await.map_err(|e| {
        MaintError::Transfer(TransferError::Io(std::io::Error::other(format!(
            "the file work did not end: {e}"
        ))))
    })
}

/// Maintenance on one backend: the runtime's client and what its
/// comparison needs, the image, the Hub's installation id, the held
/// `transfer` directory, and what was left.
#[derive(Debug)]
pub struct Maint {
    client: Client,
    runtime: Runtime,
    image: MaintImage,
    hub: String,
    limits: MaintLimits,
    transfer: Transfer,
    state: Mutex<State>,
}

/// What became of an operation's container.
enum Fate {
    /// Not asked for yet.
    None,
    /// Its create was sent, and no answer came yet.
    Creating,
    /// Made (this id), and not yet deleted or counted.
    Made(String),
    /// Deleted, or counted as left by the operation itself.
    Settled,
}

/// An operation under way: its container's name is in `running` until
/// this is dropped, however the operation ends. When its future is
/// dropped before the operation settled its container (C122(5)), the
/// container is counted as left: one being created, as one that cannot
/// have run; one made, as one that may run, with its tree busy until the
/// housekeeping removes it.
struct Running<'a> {
    maint: &'a Maint,
    name: String,
    tree: PathBuf,
    fate: Fate,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut state = self.maint.state();
        state.running.remove(&self.name);
        let left = match std::mem::replace(&mut self.fate, Fate::Settled) {
            Fate::Creating => Left {
                id: None,
                busy: Vec::new(),
            },
            Fate::Made(id) => Left {
                id: Some(id),
                busy: vec![self.tree.clone()],
            },
            Fate::None | Fate::Settled => return,
        };
        state.left.insert(self.name.clone(), left);
    }
}

impl Maint {
    /// `hub` is the Hub's installation id, the value of the label
    /// [`HUB_LABEL`] on every container of the Hub's; `runtime` what the
    /// comparison of each container with its plan needs.
    pub fn new(
        client: Client,
        runtime: Runtime,
        image: MaintImage,
        hub: String,
        limits: MaintLimits,
        transfer: Transfer,
    ) -> Maint {
        Maint {
            client,
            runtime,
            image,
            hub,
            limits,
            transfer,
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The held `transfer` directory.
    pub fn transfer(&self) -> &Transfer {
        &self.transfer
    }

    /// How many maintenance containers this Hub knows it left
    /// ([`MAX_LEFT_OVER`] at most, with those under way).
    pub fn left_over(&self) -> usize {
        self.state().left.len()
    }

    /// How many maintenance operations are under way.
    pub fn under_way(&self) -> usize {
        self.state().running.len()
    }

    /// The container's plan for `op` on `tree`, with `op_dir` if the
    /// operation needs one; checked by `spec::check` when it is made.
    pub fn plan(
        &self,
        op: &MaintOp,
        tree: &Tree,
        op_dir: Option<&OpDir>,
    ) -> Result<ContainerPlan, MaintError> {
        if let Tree::OpDir(name) = tree
            && !transfer::is_op_name(name)
        {
            return Err(MaintError::Plan(format!(
                "`{}` is not the name of an operation directory",
                name.escape_debug()
            )));
        }
        for name in tree.names() {
            if !is_name(name) {
                return Err(MaintError::Plan(format!(
                    "`{}` is not a name of a tree",
                    name.escape_debug()
                )));
            }
        }
        match (op.op_dir(), op_dir) {
            (Some(_), None) => {
                return Err(MaintError::Plan(format!(
                    "`maint {}` needs an operation directory",
                    op.word()
                )));
            }
            (None, Some(_)) => {
                return Err(MaintError::Plan(format!(
                    "`maint {}` mounts no operation directory",
                    op.word()
                )));
            }
            _ => {}
        }
        let shim_args = shim_args(op, tree, op_dir)?;
        let path = tree.path();
        let mut mounts = vec![Mount {
            source: path.clone(),
            target: path,
            writable: op.writes_tree(),
        }];
        if let (Some(writes), Some(op_dir)) = (op.op_dir(), op_dir) {
            mounts.push(Mount {
                source: op_dir.path(),
                target: op_dir.path(),
                writable: writes,
            });
        }
        let mut labels = BTreeMap::new();
        labels.insert(HUB_LABEL.to_owned(), self.hub.clone());
        labels.insert(OP_LABEL.to_owned(), op.word().to_owned());
        let name = format!(
            "openseat-maint-{}",
            transfer::random_hex().map_err(|e| MaintError::Plan(e.to_string()))?
        );
        Ok(ContainerPlan {
            role: Role::Maint,
            name,
            image_id: self.image.id.clone(),
            user: (RUNTIME_ID, RUNTIME_ID),
            work_dir: PathBuf::from("/"),
            image_env: self.image.env.clone(),
            mounts,
            tmp_bytes: self.limits.tmp_bytes,
            limits: spec::Limits {
                memory_bytes: self.limits.memory_bytes,
                cpu_quota: self.limits.cpu_quota,
                pids: self.limits.pids,
            },
            network: Net::None,
            labels,
            shim_args,
            stop_timeout: Duration::from_secs(5),
            capabilities: MAINT_CAPABILITIES.to_vec(),
        })
    }

    /// Admits an operation whose container is `name` on `tree`, or says
    /// why it is busy (C120(2)).
    fn admit(&self, name: &str, tree: &Path) -> Result<Running<'_>, MaintError> {
        let mut state = self.state();
        // Each operation under way may be left: counted together, so that
        // the bound holds for operations admitted at the same time (C122(5)).
        let (left, under_way) = (state.left.len(), state.running.len());
        if left + under_way >= MAX_LEFT_OVER {
            return Err(MaintError::Busy(format!(
                "{left} maintenance containers could not be removed and {under_way} are under \
                 way (at most {MAX_LEFT_OVER} together); no other is made until one ends or \
                 housekeeping removes them"
            )));
        }
        if let Some((other, busy)) = state.left.iter().find_map(|(other, left)| {
            left.busy
                .iter()
                .find(|t| overlaps(t, tree))
                .map(|t| (other, t))
        }) {
            return Err(MaintError::Busy(format!(
                "the maintenance container `{other}`, which may still run, has {} mounted; {} \
                 is busy until it is gone",
                busy.display(),
                tree.display()
            )));
        }
        state.running.insert(name.to_owned());
        Ok(Running {
            maint: self,
            name: name.to_owned(),
            tree: tree.to_path_buf(),
            fate: Fate::None,
        })
    }

    /// Runs `op` on `tree` in a maintenance container, with `op_dir`
    /// mounted if the operation needs one, and waits for it at most
    /// `limit`. The container is compared with its plan before it starts
    /// (C120(1)) and deleted however it ends; what cannot be deleted is
    /// [`MaintError::LeftOver`] and counted. Returns how it ended: the
    /// exit status from Podman's `wait`, and nothing else (the shim's
    /// `maint` mode writes no record; see the module). The status is not
    /// judged here: 1 is an answer for [`MaintOp::HasDir`] and
    /// [`MaintOp::IsEmpty`]. [`MaintError::Busy`] creates nothing.
    ///
    /// The caller must not drop this future before it ends (for example
    /// under a time limit of its own): `limit` bounds it. If it is dropped
    /// after the create, its container is counted as left and, once made,
    /// as one that may run, so its tree stays busy until the housekeeping
    /// removes it (C122(5)); an operation directory a dropped crossing
    /// leaves is kept and reported ([`transfer::Transfer::take_dropped`]).
    pub async fn run(
        &self,
        op: &MaintOp,
        tree: &Tree,
        op_dir: Option<&OpDir>,
        limit: Duration,
    ) -> Result<ExitRecord, MaintError> {
        let plan = self.plan(op, tree, op_dir)?;
        let tree = tree.path();
        let mut running = self.admit(&plan.name, &tree)?;
        running.fate = Fate::Creating;
        let created = self.client.create(&plan).await;
        let created = match created {
            Ok(created) => created,
            // Sent, and no whole answer: it may be made, but not started.
            Err(ApiError::LeftOver { name, message }) => {
                running.fate = Fate::Settled;
                return Err(self.left(&name, None, None, false, &tree, message));
            }
            // Not sent, refused, or made and deleted again by the client.
            Err(e) => {
                running.fate = Fate::Settled;
                return Err(MaintError::Api(e));
            }
        };
        running.fate = Fate::Made(created.id.clone());
        let ended = self.made(&plan, &created.id, &tree, limit).await;
        running.fate = Fate::Settled;
        ended
    }

    /// [`Maint::run`] once its container `id` is made: initialised,
    /// compared, started, waited for and deleted; each way out deletes it
    /// or counts it.
    async fn made(
        &self,
        plan: &ContainerPlan,
        id: &str,
        tree: &Path,
        limit: Duration,
    ) -> Result<ExitRecord, MaintError> {
        let name = plan.name.clone();
        let (id, tree) = (id.to_owned(), tree.to_path_buf());
        // Compared once initialised: only then is it what will run (C123(1)).
        if let Err(e) = self.client.init(&id).await {
            // As for a start: a refusal is an answer; anything else may
            // have gone further.
            let may_run = !matches!(e, ApiError::Status { .. });
            return Err(self
                .delete(&id, &name, None, may_run, &tree, MaintError::Api(e))
                .await);
        }
        match self.client.inspect(&id).await {
            Ok(found) => {
                let differences = drift::differences(
                    &found,
                    &self.runtime.info,
                    plan,
                    &self.runtime.service,
                    self.runtime.setup,
                );
                if !differences.is_empty() {
                    let differs = MaintError::Differs {
                        name: name.clone(),
                        differences,
                    };
                    return Err(self.delete(&id, &name, None, false, &tree, differs).await);
                }
            }
            Err(e) => {
                return Err(self
                    .delete(&id, &name, None, false, &tree, MaintError::Api(e))
                    .await);
            }
        }
        if let Err(e) = self.client.start(&id).await {
            // A refusal is an answer; anything else may have started it.
            let may_run = !matches!(e, ApiError::Status { .. });
            return Err(self
                .delete(&id, &name, None, may_run, &tree, MaintError::Api(e))
                .await);
        }
        let status = match self.client.wait(&id, limit).await {
            Ok(status) => status,
            Err(ApiError::Timeout { .. }) => {
                let timed_out = MaintError::TimedOut {
                    name: name.clone(),
                    limit,
                };
                return Err(self.delete(&id, &name, None, true, &tree, timed_out).await);
            }
            Err(e) => {
                return Err(self
                    .delete(&id, &name, None, true, &tree, MaintError::Api(e))
                    .await);
            }
        };
        match self.client.delete(&id).await {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => Ok(ExitRecord {
                status: Some(status),
                ..ExitRecord::default()
            }),
            Err(e) => Err(self.left(
                &name,
                Some(&id),
                Some(status),
                // It ended; a delete that did not answer may still be
                // stopping nothing.
                false,
                &tree,
                format!("it ended with status {status}, but deleting it failed: {e}"),
            )),
        }
    }

    /// Counts the container `name` as left, busy on `tree` if it may still
    /// run, and says so.
    fn left(
        &self,
        name: &str,
        id: Option<&str>,
        status: Option<i32>,
        may_run: bool,
        tree: &Path,
        message: String,
    ) -> MaintError {
        self.state().left.insert(
            name.to_owned(),
            Left {
                id: id.map(str::to_owned),
                busy: if may_run {
                    vec![tree.to_path_buf()]
                } else {
                    Vec::new()
                },
            },
        );
        MaintError::LeftOver {
            name: name.to_owned(),
            status,
            may_run,
            message,
        }
    }

    /// Deletes the container `id` (named `name`) after `failure`;
    /// `failure` itself when that worked, [`MaintError::LeftOver`] when
    /// not. A delete that did not answer may still be stopping it: it may
    /// run if `may_run`, or if the delete itself did not answer.
    async fn delete(
        &self,
        id: &str,
        name: &str,
        status: Option<i32>,
        may_run: bool,
        tree: &Path,
        failure: MaintError,
    ) -> MaintError {
        match self.client.delete(id).await {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => failure,
            Err(e) => {
                let unanswered = !matches!(e, ApiError::Status { .. });
                self.left(
                    name,
                    Some(id),
                    status,
                    may_run || unanswered,
                    tree,
                    format!("{failure}; deleting the container failed: {e}"),
                )
            }
        }
    }

    /// [`Maint::run`], accepting only status 0.
    pub async fn run_ok(
        &self,
        op: &MaintOp,
        tree: &Tree,
        op_dir: Option<&OpDir>,
        limit: Duration,
    ) -> Result<(), MaintError> {
        let ended = self.run(op, tree, op_dir, limit).await?;
        match ended.status {
            Some(0) => Ok(()),
            status => Err(MaintError::Failed {
                op: op.word(),
                tree: tree.path(),
                status: status.unwrap_or(-1),
            }),
        }
    }

    /// A new operation directory, made on a thread for blocking work.
    async fn op_dir(&self) -> Result<OpDir, MaintError> {
        let transfer = self.transfer.try_clone().map_err(TransferError::Io)?;
        Ok(blocking(move || OpDir::make(&transfer))
            .await?
            .map_err(TransferError::Io)?)
    }

    /// Into the runtime's tree: the Hub's tree `from` is archived into a
    /// new operation directory ([`transfer::from_hub`]), and maintenance
    /// unpacks it into `tree`, which must be there and empty, giving every
    /// entry to the container-side `uid` and `gid`. The operation directory
    /// is removed with its archive afterwards, whatever the outcome
    /// ([`MaintError::OpDirKept`] when it cannot be); on a failure, what
    /// was unpacked is left in `tree` for the caller to remove (by its
    /// parent). The archive work runs on a thread for blocking work. The
    /// caller holds the space, run or build `tree` belongs to.
    pub async fn cross_in(
        &self,
        from: &Path,
        tree: &Tree,
        (uid, gid): (u32, u32),
        limits: Limits,
        limit: Duration,
    ) -> Result<openseat_shim::Summary, MaintError> {
        let op_dir = self.op_dir().await?;
        let from = from.to_path_buf();
        let (op_dir, packed) = blocking(move || {
            let packed = transfer::from_hub(&op_dir, &from, limits);
            (op_dir, packed)
        })
        .await?;
        let done = match packed {
            Ok(summary) => self
                .run_ok(
                    &MaintOp::Unpack { uid, gid, limits },
                    tree,
                    Some(&op_dir),
                    limit,
                )
                .await
                .map(|()| summary),
            Err(e) => Err(e.into()),
        };
        finish(op_dir, done).await
    }

    /// Out of the runtime's tree: maintenance archives `tree` into a new
    /// operation directory by the archive's rules, and the Hub unpacks it
    /// into its own empty directory `into`, checking it again
    /// ([`transfer::to_hub`]). The operation directory is removed with its
    /// archive afterwards, whatever the outcome ([`MaintError::OpDirKept`]
    /// when it cannot be). The archive work runs on a thread for blocking
    /// work. The caller holds the space, run or build `tree` belongs to.
    pub async fn cross_out(
        &self,
        tree: &Tree,
        into: &Path,
        limits: Limits,
        limit: Duration,
    ) -> Result<openseat_shim::Summary, MaintError> {
        let op_dir = self.op_dir().await?;
        let done = match self
            .run_ok(&MaintOp::Pack { limits }, tree, Some(&op_dir), limit)
            .await
        {
            Ok(()) => {
                let into = into.to_path_buf();
                let (back, unpacked) = blocking(move || {
                    let unpacked = transfer::to_hub(&op_dir, &into, limits);
                    (op_dir, unpacked)
                })
                .await?;
                return finish(back, unpacked.map_err(MaintError::from)).await;
            }
            Err(e) => Err(e),
        };
        finish(op_dir, done).await
    }

    /// Removes every maintenance container of this Hub's (by the labels
    /// [`HUB_LABEL`] and `openseat.role`) but those of operations under
    /// way in this process, whatever its state: at the Hub's start, before
    /// any maintenance runs, and in housekeeping (C116(3), C120(2)). A
    /// container counted as left that the list no longer holds, or that is
    /// removed now, is no longer counted (one whose create was lost but
    /// that the runtime has not made yet is then not counted either). One
    /// it cannot remove is counted (C122(5)), also when this process did not
    /// leave it (a restart): when its state says it may run, the trees it
    /// mounts are busy (all of the kind's trees when `list` names none).
    /// Returns the names removed and those that could not be, each with
    /// why.
    pub async fn remove_left_over(&self) -> Result<LeftOvers, MaintError> {
        let listed = self
            .client
            .list(HUB_LABEL, &self.hub)
            .await
            .map_err(MaintError::Api)?;
        let mut out = LeftOvers::default();
        let mut still: BTreeSet<String> = BTreeSet::new();
        let mut kept: Vec<(String, Left)> = Vec::new();
        for container in listed {
            if container.labels.get(spec::ROLE_LABEL).map(String::as_str)
                != Some(Role::Maint.as_str())
            {
                continue;
            }
            let shown = container
                .names
                .first()
                .map(|n| n.trim_start_matches('/').to_owned())
                .unwrap_or_else(|| container.id.clone());
            if self.state().running.contains(&shown) {
                continue;
            }
            match self.client.delete(&container.id).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => out.removed.push(shown),
                Err(e) => {
                    still.insert(shown.clone());
                    still.insert(container.id.clone());
                    kept.push((
                        shown.clone(),
                        Left {
                            id: Some(container.id.clone()),
                            busy: if may_run(container.state.as_deref()) {
                                busy_trees(&container.mounts)
                            } else {
                                Vec::new()
                            },
                        },
                    ));
                    out.kept.push((shown, e.to_string()));
                }
            }
        }
        let mut state = self.state();
        state.left.retain(|name, left| {
            still.contains(name) || left.id.as_ref().is_some_and(|id| still.contains(id))
        });
        for (name, found) in kept {
            // What this process knew of it already stays, the trees of both.
            let entry = state.left.entry(name).or_insert(Left {
                id: None,
                busy: Vec::new(),
            });
            entry.id = found.id;
            for tree in found.busy {
                if !entry.busy.contains(&tree) {
                    entry.busy.push(tree);
                }
            }
        }
        Ok(out)
    }
}

/// Whether a container in the state `list` gives may still run: any state
/// but one in which it has not started or has ended (an unknown state
/// may).
fn may_run(state: Option<&str>) -> bool {
    !matches!(
        state,
        Some("created" | "configured" | "initialized" | "exited" | "stopped")
    )
}

/// The trees of the kind a container that may run keeps busy: the targets
/// of its mounts under `data`, `transfer` and the runtime root; every tree
/// of the kind when it names none (C122(5): not known is all).
fn busy_trees(mounts: &[String]) -> Vec<PathBuf> {
    let ours: Vec<PathBuf> = mounts
        .iter()
        .filter(|m| {
            [
                format!("{DATA_ROOT}/data/"),
                format!("{DATA_ROOT}/transfer/"),
                format!("{RUN_ROOT}/"),
            ]
            .iter()
            .any(|root| m.starts_with(root.as_str()))
        })
        .map(PathBuf::from)
        .collect();
    if ours.is_empty() {
        vec![
            PathBuf::from(format!("{DATA_ROOT}/data")),
            PathBuf::from(format!("{DATA_ROOT}/transfer")),
            PathBuf::from(RUN_ROOT),
        ]
    } else {
        ours
    }
}

/// What [`Maint::remove_left_over`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeftOvers {
    pub removed: Vec<String>,
    pub kept: Vec<(String, String)>,
}

/// Removes the operation directory after a crossing, on a thread for
/// blocking work; a directory that cannot be removed is always said
/// ([`MaintError::OpDirKept`]), with the crossing's own failure if there
/// was one.
async fn finish<T>(op_dir: OpDir, done: Result<T, MaintError>) -> Result<T, MaintError> {
    let dir = op_dir.host_path();
    let removed = match blocking(move || op_dir.remove()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match (done, removed) {
        (done, Ok(())) => done,
        (done, Err(why)) => Err(MaintError::OpDirKept {
            dir,
            why,
            after: done.err().map(Box::new),
        }),
    }
}

/// Reads the exit record `name` (normally `exit`) in the directory `dir`
/// as claims (C94, C118(1)), through the shim library's
/// [`exit::read_claims`]: relative to the held descriptor, without
/// following a link or blocking, only a regular file with one name, owned
/// by `owner` (the host id the record's writer runs as), of at most 4 KiB.
/// Anything it refuses, and a record that is not there, is `None`: no
/// record, never an error.
///
/// Which of two cases a caller is in:
///
/// *   An instance's or a run's runtime directory: the record is a claim
///     **of the space**, not a fact. Another container of the same space
///     that still runs can change it. The exit status and a kill for
///     memory always come from Podman's own answer (`wait`, `inspect`),
///     never from here; a claim that a time limit ended the command is
///     believed only when the Hub's own clock says it had passed; nothing
///     that reaches beyond the space rests on a claim. [`describe_end`]
///     keeps to that.
/// *   A maintenance container: it runs only the shim, so a record there
///     would be the shim's own only while no other container runs with
///     the tree it mounts (C120(6)); a category directory holds what
///     running instances write. (The shim's `maint` mode writes none
///     today.)
pub fn claims(dir: BorrowedFd<'_>, name: &str, owner: u32) -> Option<ExitRecord> {
    exit::read_claims(dir, name, owner).ok()
}

/// How a container ended: the facts from Podman, beside the claims.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ended {
    /// The exit status: Podman's (`wait`, `State.ExitCode`).
    pub status: Option<i32>,
    /// Whether the kernel killed it for memory: Podman's
    /// (`State.OOMKilled`), `None` when Podman did not say (C118(1)).
    pub oom_killed: Option<bool>,
    /// Whether its time limit ended it: claimed, and the Hub's own clock
    /// agrees.
    pub deadline: bool,
    /// The record as claims of the space, for showing as such: never a
    /// fact (its `status` and `oom_kills` are not Podman's).
    pub claims: Option<ExitRecord>,
}

/// How a container ended, described from Podman's exit status and kill
/// for memory and, at most as claims, the record: the status and the kill
/// are always Podman's; `deadline` is kept only when `deadline_passed`
/// (the Hub's own clock) agrees with the claim; the rest of the record is
/// kept apart, as claims.
pub fn describe_end(
    status: Option<i32>,
    oom_killed: Option<bool>,
    claims: Option<ExitRecord>,
    deadline_passed: bool,
) -> Ended {
    Ended {
        status,
        oom_killed,
        deadline: claims.is_some_and(|c| c.deadline) && deadline_passed,
        claims,
    }
}
