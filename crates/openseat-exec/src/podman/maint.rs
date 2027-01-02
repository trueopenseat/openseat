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
//! operations admitted at the same time, and at most eight run. What a
//! container that may still run (its start, wait or delete did not
//! answer) acts on, and its operation directory, are busy until that
//! container is gone (C127(5)): an operation that walks a tree (removes,
//! clears, packs, unpacks, or changes owners) waits for a busy tree above,
//! at or beneath what it acts on; one that only looks at or makes one name
//! waits only for a busy tree at or above that name, so a leftover beneath
//! one space's name never stops another space's. The answer names only
//! what the operation acts on; which container and tree is for the log
//! ([`MaintError::Busy`]). [`Maint::remove_left_over`] removes leftovers
//! by label, at the Hub's start and in housekeeping (4.3-F calls it); a
//! pass stops counting only what was counted when it listed and that it
//! found gone (C127(1)), and what it cannot remove is counted and, when it
//! may still run, keeps what it acts on busy, also after a restart. An
//! operation whose future is dropped after its create counts its container
//! in the same way.
//!
//! The eight come out of the entry's reserve of [`CONTAINER_RESERVE`] (32)
//! containers, which 4.3-D counts against C116(3)'s 936; the other
//! [`OTHER_RESERVE`] (24) are for the probes and self-tests, which 4.3-F
//! keeps within that number.
//!
//! **Volumes** (GX-27). The directory of the backend's volumes is the only
//! tree at another path inside the container than outside:
//! [`spec::VOLUMES_DIR`], for on the host it is where the operator put it.
//! An operation on one volume mounts that directory and touches one name in
//! it; only a measure mounts the volume alone, read-only. What an app in
//! the volume's group writes meanwhile is met by the shim's own walks
//! (`openseat_shim::volume`).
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
//! the checks [`MaintOp::HasDir`], [`MaintOp::Owns`], [`MaintOp::Mkdir`]
//! and [`MaintOp::ClearOwned`], the answers of [`status`]; for
//! [`MaintOp::IsEmpty`], 0 and 1 are answers). The shim's `maint` mode writes no exit record, and with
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
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use openseat_shim::Limits;
use openseat_shim::exit::{self, ExitRecord};
use openseat_types::id::{SpaceId, VolumeId};

use crate::podman::api::{ApiError, Call, Client, Info};
use crate::podman::drift::{self, Difference, ServiceLimits};
use crate::podman::spec::{
    self, Category, ContainerPlan, DATA_ROOT, HUB_LABEL, ImageEnv, MAINT_CAPABILITIES, MAKER_LABEL,
    Mount, Net, RUN_ROOT, Role,
};
use crate::podman::transfer::{self, OpDir, Transfer, TransferError};

/// The label that holds a maintenance container's operation.
pub const OP_LABEL: &str = "openseat.maint";

/// A new maker's identity (the value of [`MAKER_LABEL`], C134(4)): this
/// process's id and start time (clock ticks since boot, from
/// `/proc/self/stat`), and 8 random hexadecimal digits that tell two
/// objects of one process apart.
pub fn new_maker() -> String {
    let pid = std::process::id();
    let start = crate::podman::lifetime::read_process(Path::new("/proc"), i64::from(pid), None)
        .map_or(0, |seen| seen.start_time);
    let nonce = transfer::random_hex()
        .map(|h| h.chars().take(8).collect::<String>())
        .unwrap_or_else(|_| "00000000".into());
    format!("{pid}-{start}-{nonce}")
}

/// Whether the process that made a container is gone, from its
/// [`MAKER_LABEL`]: its entry under `proc_root` shows another start time,
/// or `signal` says no process has its id. A label that cannot be read
/// counts as a maker that is gone (containers made before makers were
/// labelled). Anything else, a process that cannot be seen included, is
/// a maker that may live.
pub fn maker_gone(
    value: Option<&str>,
    proc_root: &Path,
    signal: &crate::podman::lifetime::Signal,
) -> bool {
    let Some((pid, start)) = value.and_then(|v| {
        let mut parts = v.split('-');
        let pid: i32 = parts.next()?.parse().ok()?;
        let start: u64 = parts.next()?.parse().ok()?;
        Some((pid, start))
    }) else {
        return true;
    };
    match crate::podman::lifetime::read_process(proc_root, i64::from(pid), None) {
        Some(seen) => seen.start_time != start,
        None => signal(pid) == crate::podman::lifetime::Presence::NoSuch,
    }
}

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

/// The statuses of `shim maint`'s checks (C122(7), C127(3)): what
/// [`MaintOp::HasDir`], [`MaintOp::Owns`], [`MaintOp::Mkdir`] and
/// [`MaintOp::ClearOwned`] answer. 1 stays a failure of the check itself,
/// never "another id's".
pub mod status {
    /// Done, or there as asked.
    pub const AS_ASKED: i32 = 0;
    /// The operation or the check failed.
    pub const FAILED: i32 = 1;
    /// The command line was not understood.
    pub const NOT_UNDERSTOOD: i32 = 2;
    /// There is nothing at the path.
    pub const NOTHING: i32 = 3;
    /// Something else is there: not a directory, a link, another owner or
    /// group, or an entry of another owner.
    pub const SOMETHING_ELSE: i32 = 4;
    /// The directory of that owner and group, with another mode.
    pub const OTHER_MODE: i32 = 5;
    /// [`super::MaintOp::CheckVolumes`]: the first volume that is not as
    /// asked, by its place in the list added to one of these: nothing is
    /// there, no finished volume of that group is, or its quota was never
    /// confirmed.
    pub const VOLUME_NOTHING: i32 = 16;
    pub const VOLUME_ELSE: i32 = 32;
    pub const VOLUME_UNCONFIRMED: i32 = 48;

    /// Whether some operation of the shim answers `status`. Any other is
    /// not its answer: a signal ended it (128 and the signal: 137 for
    /// `KILL`), or it broke down (101).
    pub fn is_the_shims(status: i32) -> bool {
        matches!(status, 0..=7 | 16..=63)
    }
}

/// How a maintenance container ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finished {
    /// Podman's answer to `wait`.
    pub status: Option<i32>,
    /// For a status that is not the shim's ([`status::is_the_shims`]): what
    /// the runtime said of the kernel and memory. It is only for what is
    /// shown; nothing is decided by it.
    pub memory: Option<Memory>,
}

impl Finished {
    /// What the runtime said of memory, to end a sentence about a status
    /// with: nothing for one of the shim's own.
    pub(crate) fn said_of_memory(&self) -> String {
        self.memory.map(|m| format!(": {m}")).unwrap_or_default()
    }
}

/// What the runtime said, asked before the container was deleted, of a
/// container that ended with a status not the shim's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Memory {
    /// The kernel killed it for the memory limit (`State.OOMKilled`), of
    /// this many bytes.
    Killed(u64),
    /// No such kill is recorded. Podman can miss one.
    NotRecorded,
    /// The runtime did not answer, or not about this.
    Unknown,
}

impl fmt::Display for Memory {
    /// What happened and what the operator can do.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Memory::Killed(limit) => write!(
                f,
                "the kernel killed it for memory: a maintenance container may use {} MiB, the \
                 pages of files not yet written to the disk among them. Try again when the \
                 host's disk is less busy; `journalctl -k` on the host has the kernel's report",
                limit >> 20
            ),
            Memory::NotRecorded => write!(
                f,
                "the runtime did not record a kill for memory, so something else may have ended \
                 it; `journalctl -k` on the host shows whether the kernel did. It may be tried \
                 again"
            ),
            Memory::Unknown => write!(
                f,
                "the runtime could not say whether it was for memory; `journalctl -k` on the \
                 host shows whether the kernel ended it. It may be tried again"
            ),
        }
    }
}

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
    /// The directory of the backend's volumes, by its path on the host.
    Volumes(PathBuf),
    /// One volume in that directory.
    Volume(PathBuf, VolumeId),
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
    /// The tree's path on the host, where it is not the one inside.
    fn volumes_root(&self) -> Option<&Path> {
        match self {
            Tree::Volumes(root) | Tree::Volume(root, _) => Some(root),
            _ => None,
        }
    }

    /// The tree's path on the host.
    pub fn source(&self) -> PathBuf {
        match self {
            Tree::Volumes(root) => root.clone(),
            Tree::Volume(root, id) => root.join(id.to_string()),
            _ => self.path(),
        }
    }

    /// The tree's path inside the container; the same as outside, but for
    /// volumes.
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
            Tree::Volumes(_) => PathBuf::from(spec::VOLUMES_DIR),
            Tree::Volume(_, id) => PathBuf::from(format!("{}/{id}", spec::VOLUMES_DIR)),
        }
    }

    fn names(&self) -> Vec<&str> {
        match self {
            Tree::Category(_)
            | Tree::Space(_)
            | Tree::Bundles(_)
            | Tree::Volumes(_)
            | Tree::Volume(..) => Vec::new(),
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
    /// `uid` and `gid`, with `mode` (at most 0777). One already there with
    /// that owner and group is taken and given `mode` again (C127(3));
    /// anything else there is [`status::SOMETHING_ELSE`].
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
    /// the container-side owner `uid`, group `gid` and `mode`:
    /// [`status::AS_ASKED`]; [`status::NOTHING`] nothing is there;
    /// [`status::SOMETHING_ELSE`] not a directory, a link, or another owner
    /// or group; [`status::OTHER_MODE`] that owner's directory with another
    /// mode. 1 is a failure of the check. The tree is mounted read-only.
    HasDir {
        name: String,
        uid: u32,
        gid: u32,
        mode: u32,
    },
    /// Whether `name` in the tree is a directory (not a link) of the
    /// container-side owner `uid` and group `gid`, whatever its mode, and
    /// each of `children` (a name, its owner and group) in it either not
    /// there or a directory of its own owner and group (C127(3), C127(7)):
    /// [`status::AS_ASKED`], [`status::NOTHING`] when `name` is not there,
    /// [`status::SOMETHING_ELSE`]. The tree is mounted read-only.
    Owns {
        name: String,
        uid: u32,
        gid: u32,
        children: Vec<(String, u32, u32)>,
    },
    /// Whether the tree has no entry: status 0 empty, 1 not. Read-only.
    IsEmpty,
    /// Removes every entry of the tree and leaves the tree (C94).
    Clear,
    /// [`MaintOp::Clear`], but only when every entry of the tree is the
    /// container-side `uid`'s: otherwise [`status::SOMETHING_ELSE`] and
    /// nothing is removed (C127(2)).
    ClearOwned { uid: u32 },
    /// Removes each entry of the tree (a run's directory, under
    /// `data/runs`) whose `work` or `output` is a directory of the
    /// container-side `uid`; leaves the others: the runs of a space whose
    /// records are gone, found by ownership (4.3-F, B2).
    RemoveOwned { uid: u32 },
    /// Checks an environment its build wrote and makes it the runtime
    /// user's and read-only; on a refusal removes it.
    FinishBuild,
    /// Writes the tree as the operation directory's archive. The tree is
    /// mounted read-only, the operation directory read-write. `moving`:
    /// by the rules of a move of a space's data (`--move`, C142(3)).
    Pack { limits: Limits, moving: bool },
    /// Unpacks the operation directory's archive into the tree, which must
    /// be empty, giving every entry to `uid` and `gid`. The operation
    /// directory is mounted read-only. A refused archive is answered 1,
    /// its refusal written into the operation directory as
    /// [`MaintOp::Pack`] writes it. `moving`: the tree's file system is
    /// synced before it answers (`--move`, C142(2)).
    Unpack {
        uid: u32,
        gid: u32,
        limits: Limits,
        moving: bool,
    },
    /// Measures the tree by every rule of the archive of a move, changing
    /// nothing, and writes its bytes and entries into the operation
    /// directory ([`transfer::SIZE`]); a tree those rules refuse is
    /// answered 1, its refusal written there as [`MaintOp::Pack`] writes
    /// it; an entry gone while it is counted is left out. The tree is
    /// mounted read-only, the operation directory read-write (4.3-K,
    /// C142(3), (6)).
    Measure { limits: Limits },
    /// Makes the volume `id` of the group `gid`, empty; `unconfirmed`: it
    /// waits for its hard quota ([`MaintOp::ConfirmVolume`]).
    /// [`status::SOMETHING_ELSE`] when anything is there. This and the
    /// other operations on volumes but the measure act on one name in
    /// [`Tree::Volumes`].
    MakeVolume {
        id: VolumeId,
        gid: u32,
        unconfirmed: bool,
    },
    /// The quota of the volume `id` is set.
    ConfirmVolume { id: VolumeId },
    /// Whether each of these volumes, with its group, is there and
    /// finished; else the first that is not, as [`status`] has it. The tree
    /// is mounted read-only.
    CheckVolumes { volumes: Vec<(VolumeId, u32)> },
    /// Measures the volume of [`Tree::Volume`], of the group `gid`, mounted
    /// read-only, into the operation directory.
    MeasureVolume { gid: u32 },
    /// Removes the volume `id` with what it holds, or what an earlier
    /// removal left; [`status::NOTHING`] when nothing is there.
    RemoveVolume { id: VolumeId },
}

impl MaintOp {
    /// The operation's word, as `shim maint` takes it and as the label
    /// [`OP_LABEL`] holds it.
    pub fn word(&self) -> &'static str {
        match self {
            MaintOp::Mkdir { .. } => "mkdir",
            MaintOp::Remove { .. } => "remove",
            MaintOp::HasDir { .. } => "check-dir",
            MaintOp::Owns { .. } => "owns",
            MaintOp::IsEmpty => "empty",
            MaintOp::Clear | MaintOp::ClearOwned { .. } => "clear",
            MaintOp::RemoveOwned { .. } => "remove-owned",
            MaintOp::FinishBuild => "finish-build",
            MaintOp::Pack { .. } => "pack",
            MaintOp::Unpack { .. } => "unpack",
            MaintOp::Measure { .. } => "measure",
            MaintOp::MakeVolume { .. } => "make-volume",
            MaintOp::ConfirmVolume { .. } => "confirm-volume",
            MaintOp::CheckVolumes { .. } => "check-volumes",
            MaintOp::MeasureVolume { .. } => "measure-volume",
            MaintOp::RemoveVolume { .. } => "remove-volume",
        }
    }

    /// Whether the tree is mounted writable.
    pub fn writes_tree(&self) -> bool {
        !matches!(
            self,
            MaintOp::HasDir { .. }
                | MaintOp::Owns { .. }
                | MaintOp::IsEmpty
                | MaintOp::Pack { .. }
                | MaintOp::Measure { .. }
                | MaintOp::CheckVolumes { .. }
                | MaintOp::MeasureVolume { .. }
        )
    }

    /// Whether the operation walks what it acts on (C127(5)): removes,
    /// clears, packs, unpacks, or changes the owner of every entry. Such
    /// an operation waits while a container that may still run has what it
    /// acts on, a tree beneath it or one above it mounted. Every other
    /// operation only looks at or makes one name, and waits only for a
    /// busy tree at or above that name.
    pub fn walks(&self) -> bool {
        matches!(
            self,
            MaintOp::Remove { .. }
                | MaintOp::Clear
                | MaintOp::ClearOwned { .. }
                | MaintOp::RemoveOwned { .. }
                | MaintOp::FinishBuild
                | MaintOp::Pack { .. }
                | MaintOp::Unpack { .. }
                | MaintOp::Measure { .. }
                | MaintOp::MeasureVolume { .. }
                | MaintOp::RemoveVolume { .. }
        )
    }

    /// What the operation acts on in `tree`: the names it looks at, makes or
    /// removes (one, but for volumes looked at together), or else the tree
    /// itself.
    pub fn targets(&self, tree: &Tree) -> Vec<PathBuf> {
        let one = match self {
            MaintOp::CheckVolumes { volumes } => {
                return volumes
                    .iter()
                    .map(|(id, _)| tree.path().join(id.to_string()))
                    .collect();
            }
            MaintOp::MakeVolume { id, .. }
            | MaintOp::ConfirmVolume { id }
            | MaintOp::RemoveVolume { id } => tree.path().join(id.to_string()),
            MaintOp::Mkdir { name, .. }
            | MaintOp::Remove { name }
            | MaintOp::HasDir { name, .. }
            | MaintOp::Owns { name, .. } => tree.path().join(name),
            _ => tree.path(),
        };
        vec![one]
    }

    /// Whether the operation needs an operation directory, and whether it
    /// writes there: `Some(true)` for `Pack`, `Some(false)` for `Unpack`.
    pub fn op_dir(&self) -> Option<bool> {
        match self {
            MaintOp::Pack { .. } | MaintOp::Measure { .. } | MaintOp::MeasureVolume { .. } => {
                Some(true)
            }
            // Read-write: a refusal is written beside the archive (C142(5)).
            MaintOp::Unpack { .. } => Some(true),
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
    let answer = || -> Result<String, MaintError> {
        op_dir
            .map(|op| op.size_path().to_string_lossy().into_owned())
            .ok_or_else(|| {
                MaintError::Plan(format!(
                    "`maint {}` needs an operation directory",
                    op.word()
                ))
            })
    };
    // The operations on volumes, and no other, are on the trees of volumes.
    let fits = match op {
        MaintOp::MakeVolume { .. }
        | MaintOp::ConfirmVolume { .. }
        | MaintOp::CheckVolumes { .. }
        | MaintOp::RemoveVolume { .. } => matches!(tree, Tree::Volumes(_)),
        MaintOp::MeasureVolume { .. } => matches!(tree, Tree::Volume(..)),
        _ => tree.volumes_root().is_none(),
    };
    if !fits {
        return Err(MaintError::Plan(format!(
            "`maint {}` is not for the tree {tree_path}",
            op.word()
        )));
    }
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
        MaintOp::Owns {
            name,
            uid,
            gid,
            children,
        } => {
            args.extend([entry(name)?, uid.to_string(), gid.to_string()]);
            for (child, uid, gid) in children {
                if !is_name(child) {
                    return Err(MaintError::Plan(format!(
                        "`{}` is not a name maintenance looks at",
                        child.escape_debug()
                    )));
                }
                args.extend([child.clone(), uid.to_string(), gid.to_string()]);
            }
        }
        MaintOp::ClearOwned { uid } | MaintOp::RemoveOwned { uid } => {
            args.extend([tree_path, uid.to_string()]);
        }
        MaintOp::IsEmpty | MaintOp::Clear | MaintOp::FinishBuild => args.push(tree_path),
        MaintOp::Pack { limits, moving } => {
            args.extend([tree_path, archive()?]);
            if *moving {
                args.push("--move".to_owned());
            }
            args.extend(limit_args(limits));
        }
        MaintOp::Unpack {
            uid,
            gid,
            limits,
            moving,
        } => {
            args.extend([archive()?, tree_path, uid.to_string(), gid.to_string()]);
            if *moving {
                args.push("--move".to_owned());
            }
            args.extend(limit_args(limits));
        }
        MaintOp::Measure { limits } => {
            args.extend([tree_path, answer()?]);
            args.extend(limit_args(limits));
        }
        MaintOp::MakeVolume {
            id,
            gid,
            unconfirmed,
        } => {
            args.extend([format!("{tree_path}/{id}"), gid.to_string()]);
            if *unconfirmed {
                args.push("--unconfirmed".to_owned());
            }
        }
        MaintOp::ConfirmVolume { id } | MaintOp::RemoveVolume { id } => {
            args.push(format!("{tree_path}/{id}"));
        }
        MaintOp::CheckVolumes { volumes } => {
            args.push(tree_path);
            for (id, gid) in volumes {
                args.extend([id.to_string(), gid.to_string()]);
            }
        }
        MaintOp::MeasureVolume { gid } => {
            args.extend([tree_path, gid.to_string(), answer()?]);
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
    /// ([`MAX_LEFT_OVER`] together), or a container that may still run has
    /// what the operation acts on mounted (C127(5): for an operation that
    /// walks, also a tree beneath or above it; for one that looks at or
    /// makes one name, a tree at or above that name). Housekeeping's
    /// [`Maint::remove_left_over`] ends it. `why` is what is shown: it
    /// names only what this operation acts on, never the other container's
    /// tree, which may be another space's; `detail` says which container
    /// and tree, for the log only.
    Busy { why: String, detail: String },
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
    /// `memory`: see [`Finished::memory`].
    Failed {
        op: &'static str,
        tree: PathBuf,
        status: i32,
        memory: Option<Memory>,
    },
    /// The Hub's side of a crossing failed (the operation directory or
    /// its archive).
    Transfer(TransferError),
    /// A tree the caller named is there but is not the one it said
    /// (C122(7), C127(3)): something else is at `tree` (not a directory, a
    /// link, another owner or group, or an entry of another owner than
    /// `uid`), so it was neither removed nor taken.
    NotOwned { tree: PathBuf, uid: u32 },
    /// A call with a time limit for the whole (`trees::remove_space`) did
    /// not end within it (C127(7)); what is left stays, and the call may
    /// be repeated.
    OutOfTime { what: &'static str, limit: Duration },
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
    /// [`MaintError::Failed`] for `op` on `tree`, which ended so.
    pub(crate) fn failed(op: &'static str, tree: PathBuf, ended: Finished) -> MaintError {
        MaintError::Failed {
            op,
            tree,
            status: ended.status.unwrap_or(-1),
            memory: ended.memory,
        }
    }

    /// Whether the same operation may succeed when tried again later,
    /// without anything changed by the caller: [`MaintError::Busy`].
    pub fn is_busy(&self) -> bool {
        matches!(self, MaintError::Busy { .. })
    }
}

impl fmt::Display for MaintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MaintError::Plan(why) => write!(f, "maintenance was not started: {why}"),
            MaintError::Busy { why, .. } => {
                write!(f, "maintenance is busy, try again later: {why}")
            }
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
            MaintError::Failed {
                op,
                tree,
                status,
                memory,
            } => {
                write!(
                    f,
                    "`shim maint {op}` on {} ended with status {status} ({})",
                    tree.display(),
                    match status {
                        1 => "refused or failed",
                        2 => "not understood, or the tree could not be opened",
                        6 if *op == "pack" || *op == "measure" => {
                            "reading the tree or writing the archive failed, not for the tree's \
                         content; it may be tried again"
                        }
                        6 if *op == "unpack" => {
                            "writing the tree or syncing it failed, not for the archive's content; \
                         it may be tried again"
                        }
                        7 if *op == "pack" || *op == "measure" || *op == "unpack" => {
                            "the disk or a quota was full"
                        }
                        _ => "not the shim's own status",
                    }
                )?;
                match memory {
                    Some(memory) => write!(f, ": {memory}"),
                    None => Ok(()),
                }
            }
            MaintError::Transfer(e) => write!(f, "{e}"),
            MaintError::NotOwned { tree, uid } => write!(
                f,
                "{} is not a directory of the container-side id {uid}: something else is there, \
                 which is neither removed nor taken for this space",
                tree.display()
            ),
            MaintError::OutOfTime { what, limit } => write!(
                f,
                "{what} did not end within {} s; what is left stays, and it may be tried again",
                limit.as_secs()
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
    /// The trees it acts on or mounts, while it may still run; empty when
    /// it cannot.
    busy: Vec<PathBuf>,
    /// When it was counted: a create without an answer (no id) stays
    /// counted until a list made after the create's time limit has passed
    /// since then still does not show it (C127(1)).
    since: Instant,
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
pub struct Maint {
    client: Client,
    runtime: Runtime,
    image: MaintImage,
    hub: String,
    limits: MaintLimits,
    transfer: Transfer,
    /// The host's `<RUN_ROOT>/i`.
    run_i: PathBuf,
    /// This object's identity on its containers ([`MAKER_LABEL`]).
    maker: String,
    /// `/proc` and `kill(pid, 0)`, for whether another maker is gone.
    proc_root: PathBuf,
    signal: crate::podman::lifetime::Signal,
    /// Shared with the objects [`Maint::renewed`] makes from this one.
    state: Arc<Mutex<State>>,
    /// Whether the category directories were made or found
    /// (`trees::prepare_categories`), and whether the Hub's start could
    /// not make them, so that housekeeping tries again (C127(5)).
    categories_ready: Arc<AtomicBool>,
    categories_owed: Arc<AtomicBool>,
}

impl std::fmt::Debug for Maint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Maint")
            .field("hub", &self.hub)
            .field("maker", &self.maker)
            .field("run_i", &self.run_i)
            .finish_non_exhaustive()
    }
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
    /// What it acts on and its operation directory: busy while it may run.
    busy: Vec<PathBuf>,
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
                since: Instant::now(),
            },
            Fate::Made(id) => Left {
                id: Some(id),
                busy: std::mem::take(&mut self.busy),
                since: Instant::now(),
            },
            Fate::None | Fate::Settled => return,
        };
        state.left.insert(self.name.clone(), left);
    }
}

impl Maint {
    /// `hub` is the Hub's installation id, the value of the label
    /// [`HUB_LABEL`] on every container of the Hub's; `runtime` what the
    /// comparison of each container with its plan needs; `run_i` the
    /// host's path of `<RUN_ROOT>/i` (`Trees::run_i`), where the Hub looks
    /// whether a runtime directory is still there.
    pub fn new(
        client: Client,
        runtime: Runtime,
        image: MaintImage,
        hub: String,
        limits: MaintLimits,
        transfer: Transfer,
        run_i: PathBuf,
    ) -> Maint {
        Maint {
            client,
            runtime,
            image,
            hub,
            limits,
            transfer,
            run_i,
            maker: new_maker(),
            proc_root: PathBuf::from("/proc"),
            signal: crate::podman::lifetime::kill_zero(),
            state: Arc::new(Mutex::new(State::default())),
            categories_ready: Arc::new(AtomicBool::new(false)),
            categories_owed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Where whether another maker is gone is read (tests give their own
    /// `/proc` and `kill(pid, 0)`).
    pub fn with_sight(
        mut self,
        proc_root: PathBuf,
        signal: crate::podman::lifetime::Signal,
    ) -> Maint {
        self.proc_root = proc_root;
        self.signal = signal;
        self
    }

    /// The same maintenance object for a new runtime (a re-establishment
    /// in the same process, C134(4)): the same maker, the same count of
    /// what runs and what was left, the same `transfer` with its live
    /// operation directories, and the same state of the categories; only
    /// the client, the runtime's facts and the image are new.
    pub fn renewed(
        &self,
        client: Client,
        runtime: Runtime,
        image: MaintImage,
    ) -> std::io::Result<Maint> {
        Ok(Maint {
            client,
            runtime,
            image,
            hub: self.hub.clone(),
            limits: self.limits,
            transfer: self.transfer.try_clone()?,
            run_i: self.run_i.clone(),
            maker: self.maker.clone(),
            proc_root: self.proc_root.clone(),
            signal: self.signal.clone(),
            state: self.state.clone(),
            categories_ready: self.categories_ready.clone(),
            categories_owed: self.categories_owed.clone(),
        })
    }

    /// This object's identity on its containers.
    pub fn maker(&self) -> &str {
        &self.maker
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the category directories were made or found.
    pub(crate) fn categories_ready(&self) -> bool {
        self.categories_ready.load(Ordering::SeqCst)
    }

    /// Records that the category directories were made or found.
    pub(crate) fn set_categories_ready(&self) {
        self.categories_ready.store(true, Ordering::SeqCst);
        self.categories_owed.store(false, Ordering::SeqCst);
    }

    /// Whether the Hub's start could not make the category directories,
    /// and none were made since.
    pub(crate) fn categories_owed(&self) -> bool {
        self.categories_owed.load(Ordering::SeqCst) && !self.categories_ready()
    }

    /// Records that the Hub's start could not make them.
    pub(crate) fn set_categories_owed(&self) {
        self.categories_owed.store(true, Ordering::SeqCst);
    }

    /// Whether the runtime directory `<RUN_ROOT>/i/<id>` is there (as
    /// anything: what it is, maintenance checks), looked at by the Hub
    /// without following a link. Only "not there" is `false`.
    pub(crate) async fn run_dir_there(&self, id: &str) -> Result<bool, MaintError> {
        if !is_name(id) {
            return Err(MaintError::Plan(format!(
                "`{}` is not the id of a runtime directory",
                id.escape_debug()
            )));
        }
        let path = self.run_i.join(id);
        blocking(move || match std::fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        })
        .await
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
            source: tree.source(),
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
        labels.insert(MAKER_LABEL.to_owned(), self.maker.clone());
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
            volumes: spec::Volumes {
                root: tree.volumes_root().map(PathBuf::from).unwrap_or_default(),
                volumes: Vec::new(),
            },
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

    /// Admits an operation whose container is `name`, which acts on
    /// `targets` and walks them if `walks`, or says why it is busy (C120(2),
    /// C127(5)). `busy` is what it keeps busy while it may run.
    fn admit(
        &self,
        name: &str,
        targets: &[PathBuf],
        walks: bool,
        busy: Vec<PathBuf>,
    ) -> Result<Running<'_>, MaintError> {
        let mut state = self.state();
        // Each operation under way may be left: counted together, so that
        // the bound holds for operations admitted at the same time (C122(5)).
        let (left, under_way) = (state.left.len(), state.running.len());
        if left + under_way >= MAX_LEFT_OVER {
            return Err(MaintError::Busy {
                why: format!(
                    "{left} maintenance containers could not be removed and {under_way} are \
                     under way (at most {MAX_LEFT_OVER} together); no other is made until one \
                     ends or housekeeping removes them"
                ),
                detail: String::new(),
            });
        }
        // An operation that walks waits for a busy tree above, at or
        // beneath what it acts on; one that looks at or makes one name only
        // for a busy tree at or above that name.
        let waits = |t: &PathBuf| {
            targets.iter().find(|target| {
                if walks {
                    overlaps(t, target)
                } else {
                    target.starts_with(t)
                }
            })
        };
        if let Some((other, busy, target)) = state.left.iter().find_map(|(other, left)| {
            left.busy
                .iter()
                .find_map(|t| waits(t).map(|target| (other, t, target)))
        }) {
            return Err(MaintError::Busy {
                why: format!(
                    "a maintenance container that may still run has {} or a tree {} it mounted; \
                     it is busy until housekeeping removes that container",
                    target.display(),
                    if walks { "above or beneath" } else { "above" }
                ),
                detail: format!(
                    "the maintenance container `{other}` has {} mounted",
                    busy.display()
                ),
            });
        }
        state.running.insert(name.to_owned());
        Ok(Running {
            maint: self,
            name: name.to_owned(),
            busy,
            fate: Fate::None,
        })
    }

    /// Runs `op` on `tree` in a maintenance container, with `op_dir`
    /// mounted if the operation needs one, within `limit`: the create,
    /// the init, the inspect, the start and the wait each get at most what
    /// is left of it (besides their own limits), and the delete then gets
    /// its own limit once (`api_timeout`), so the call ends at most that
    /// long after `limit` (A1 of the review of 4.3-M). The container is compared with its plan before it starts
    /// (C120(1)) and deleted however it ends; what cannot be deleted is
    /// [`MaintError::LeftOver`] and counted. Returns how it ended: the
    /// exit status from Podman's `wait` (the shim's `maint` mode writes no
    /// record; see the module), and for a status that is not the shim's what
    /// the runtime says of a kill for memory ([`Finished::memory`]). The status is not
    /// judged here: [`status`] holds the answers of the checks, and 1 is an
    /// answer for [`MaintOp::IsEmpty`]. [`MaintError::Busy`] creates nothing.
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
    ) -> Result<Finished, MaintError> {
        let plan = self.plan(op, tree, op_dir)?;
        let targets = op.targets(tree);
        let mut busy = targets.clone();
        busy.extend(op_dir.map(OpDir::path));
        let mut running = self.admit(&plan.name, &targets, op.walks(), busy.clone())?;
        // Every call before the delete gets at most what is left of
        // `limit` (A1); the delete keeps its own limit, once.
        let end = tokio::time::Instant::now().checked_add(limit);
        running.fate = Fate::Creating;
        let created = Self::within(&self.client, end).create(&plan).await;
        let created = match created {
            Ok(created) => created,
            // Sent, and no whole answer: it may be made, but not started.
            Err(ApiError::LeftOver { name, message }) => {
                running.fate = Fate::Settled;
                return Err(self.left(&name, None, None, false, &busy, message));
            }
            // Not sent, refused, or made and deleted again by the client.
            Err(e) => {
                running.fate = Fate::Settled;
                return Err(MaintError::Api(e));
            }
        };
        running.fate = Fate::Made(created.id.clone());
        let ended = self.made(&plan, &created.id, &busy, limit, end).await;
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
        tree: &[PathBuf],
        limit: Duration,
        end: Option<tokio::time::Instant>,
    ) -> Result<Finished, MaintError> {
        let name = plan.name.clone();
        let id = id.to_owned();
        let within = || Self::within(&self.client, end);
        // Compared once initialised: only then is it what will run (C123(1)).
        if let Err(e) = within().init(&id).await {
            // As for a start: a refusal is an answer; anything else may
            // have gone further.
            let may_run = !matches!(e, ApiError::Status { .. });
            return Err(self
                .delete(&id, &name, None, may_run, tree, MaintError::Api(e))
                .await);
        }
        match within().inspect(&id).await {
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
                    return Err(self.delete(&id, &name, None, false, tree, differs).await);
                }
            }
            Err(e) => {
                return Err(self
                    .delete(&id, &name, None, false, tree, MaintError::Api(e))
                    .await);
            }
        }
        if let Err(e) = within().start(&id).await {
            // A refusal is an answer; anything else may have started it.
            let may_run = !matches!(e, ApiError::Status { .. });
            return Err(self
                .delete(&id, &name, None, may_run, tree, MaintError::Api(e))
                .await);
        }
        let left = end.map_or(limit, |end| {
            end.saturating_duration_since(tokio::time::Instant::now())
        });
        let status = match self.client.wait(&id, left).await {
            Ok(status) => status,
            Err(ApiError::Timeout { .. }) => {
                let timed_out = MaintError::TimedOut {
                    name: name.clone(),
                    limit,
                };
                return Err(self.delete(&id, &name, None, true, tree, timed_out).await);
            }
            Err(e) => {
                return Err(self
                    .delete(&id, &name, None, true, tree, MaintError::Api(e))
                    .await);
            }
        };
        let memory = if status::is_the_shims(status) {
            None
        } else {
            Some(self.ask_memory(&id, plan, status, end).await)
        };
        match self.client.delete(&id).await {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => Ok(Finished {
                status: Some(status),
                memory,
            }),
            Err(e) => Err(self.left(
                &name,
                Some(&id),
                Some(status),
                // It ended; a delete that did not answer may still be
                // stopping nothing.
                false,
                tree,
                format!(
                    "it ended with status {status}{}, but deleting it failed: {e}",
                    memory.map(|m| format!(" ({m})")).unwrap_or_default()
                ),
            )),
        }
    }

    /// Asks the runtime, while the container `id` is still there, whether
    /// the kernel killed it for memory, and says the answer in the log. An
    /// inspect that fails is [`Memory::Unknown`], never an error: how the
    /// operation ended is known without it. Within what is left until
    /// `end`, like every call before the delete.
    async fn ask_memory(
        &self,
        id: &str,
        plan: &ContainerPlan,
        status: i32,
        end: Option<tokio::time::Instant>,
    ) -> Memory {
        let asked = Self::within(&self.client, end).inspect(id).await;
        let memory = match &asked {
            Ok(found) => match found.state.oom_killed {
                Some(true) => Memory::Killed(plan.limits.memory_bytes),
                Some(false) => Memory::NotRecorded,
                None => Memory::Unknown,
            },
            Err(_) => Memory::Unknown,
        };
        let no_answer = asked.err().map(|e| format!(" ({e})")).unwrap_or_default();
        tracing::warn!(
            container = %plan.name,
            status,
            "the maintenance container of `shim {}` ended with a status that is not the shim's \
             own: {memory}{no_answer}",
            plan.shim_args.join(" ")
        );
        memory
    }

    /// The client with each call bounded by what is left until `end`
    /// (none: no end).
    fn within(client: &Client, end: Option<tokio::time::Instant>) -> Client {
        match end {
            Some(end) => client.capped(end.saturating_duration_since(tokio::time::Instant::now())),
            None => client.clone(),
        }
    }

    /// Counts the container `name` as left, keeping `tree` (what it acts
    /// on and its operation directory) busy if it may still run, and says
    /// so.
    fn left(
        &self,
        name: &str,
        id: Option<&str>,
        status: Option<i32>,
        may_run: bool,
        tree: &[PathBuf],
        message: String,
    ) -> MaintError {
        self.state().left.insert(
            name.to_owned(),
            Left {
                id: id.map(str::to_owned),
                busy: if may_run { tree.to_vec() } else { Vec::new() },
                since: Instant::now(),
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
        tree: &[PathBuf],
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
            _ => Err(MaintError::failed(op.word(), tree.path(), ended)),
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
    /// ([`MaintError::OpDirKept`] when it cannot be). The archive work runs
    /// on a thread for blocking work. The caller holds the space, run or
    /// build `tree` belongs to.
    ///
    /// **The caller's duty.** On a failure, what was unpacked stays in
    /// `tree`, perhaps half of it. Removing it is the caller's: by its
    /// parent with maintenance (`trees::remove_run`, `trees::remove_space`,
    /// or the build's removal), before `tree` is used again. Nothing finds
    /// it at the Hub's next start; the next [`MaintOp::Unpack`] into
    /// `tree` refuses it, since `tree` is not empty.
    pub async fn cross_in(
        &self,
        from: &Path,
        tree: &Tree,
        ids: (u32, u32),
        limits: Limits,
        limit: Duration,
    ) -> Result<openseat_shim::Summary, MaintError> {
        self.cross_in_by(from, tree, ids, limits, limit, false)
            .await
    }

    /// As [`Maint::cross_in`]; `moving`: by the rules of a move of a
    /// space's data (C142): the Hub's archive refuses extended attributes
    /// and ACLs by name, and maintenance syncs the tree's file system
    /// before it answers. A refused archive is
    /// [`TransferError::Refused`]; a full disk is an
    /// [`std::io::ErrorKind::StorageFull`] error (C142(5)).
    pub async fn cross_in_by(
        &self,
        from: &Path,
        tree: &Tree,
        (uid, gid): (u32, u32),
        limits: Limits,
        limit: Duration,
        moving: bool,
    ) -> Result<openseat_shim::Summary, MaintError> {
        let op_dir = self.op_dir().await?;
        let from = from.to_path_buf();
        let rules = if moving {
            openseat_shim::archive::Rules::MOVE
        } else {
            openseat_shim::archive::Rules::TREE
        };
        let (op_dir, packed) = blocking(move || {
            let packed = transfer::from_hub_by(&op_dir, &from, limits, rules);
            (op_dir, packed)
        })
        .await?;
        let done = match packed {
            Ok(summary) => self
                .run_ok(
                    &MaintOp::Unpack {
                        uid,
                        gid,
                        limits,
                        moving,
                    },
                    tree,
                    Some(&op_dir),
                    limit,
                )
                .await
                .map(|()| summary)
                .map_err(|e| typed(&op_dir, e)),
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
    ///
    /// **The caller's duty.** On a failure, `into` may hold part of the
    /// tree: [`transfer::to_hub`] empties it after a refusal when it can,
    /// and says so when it cannot; a failure after it began writing (the
    /// Hub's own file system) can leave entries too. Removing what is in
    /// `into`, and `into` itself, is the caller's, before `into` is used
    /// again. Nothing finds it at the Hub's next start.
    pub async fn cross_out(
        &self,
        tree: &Tree,
        into: &Path,
        limits: Limits,
        limit: Duration,
    ) -> Result<openseat_shim::Summary, MaintError> {
        self.cross_out_by(tree, into, limits, limit, false).await
    }

    /// As [`Maint::cross_out`]; `moving`: by the rules of a move of a
    /// space's data (C142(3)): maintenance refuses extended attributes and
    /// ACLs by name.
    pub async fn cross_out_by(
        &self,
        tree: &Tree,
        into: &Path,
        limits: Limits,
        limit: Duration,
        moving: bool,
    ) -> Result<openseat_shim::Summary, MaintError> {
        let op_dir = self.op_dir().await?;
        let done = match self
            .run_ok(
                &MaintOp::Pack { limits, moving },
                tree,
                Some(&op_dir),
                limit,
            )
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
            Err(e) => Err(typed(&op_dir, e)),
        };
        finish(op_dir, done).await
    }

    /// What the runtime's tree holds by the tree rules of the archive, in
    /// bytes of its regular files and entries, changing nothing: measured by
    /// maintenance ([`MaintOp::Measure`]) into a new operation directory,
    /// which is removed afterwards whatever the outcome. A tree those rules
    /// refuse is [`TransferError::Refused`], naming the entry, as for
    /// [`Maint::cross_out`] (4.3-K, K-15).
    pub async fn measure(
        &self,
        tree: &Tree,
        limits: Limits,
        limit: Duration,
    ) -> Result<(u64, u64), MaintError> {
        let op_dir = self.op_dir().await?;
        let done = match self
            .run_ok(&MaintOp::Measure { limits }, tree, Some(&op_dir), limit)
            .await
        {
            Ok(()) => op_dir
                .read_size()
                .map_err(|e| MaintError::Transfer(TransferError::Io(e))),
            Err(e) => Err(typed(&op_dir, e)),
        };
        finish(op_dir, done).await
    }

    /// What the volume `id` in `root`, of the group `gid`, holds: measured by
    /// maintenance as [`Maint::measure`] measures. A volume that cannot be
    /// measured (`openseat_shim::volume` has the bounds) is
    /// [`TransferError::Refused`].
    pub async fn measure_volume(
        &self,
        root: &Path,
        id: VolumeId,
        gid: u32,
        limit: Duration,
    ) -> Result<openseat_shim::volume::Measured, MaintError> {
        let op_dir = self.op_dir().await?;
        let tree = Tree::Volume(root.to_path_buf(), id);
        let done = match self
            .run_ok(&MaintOp::MeasureVolume { gid }, &tree, Some(&op_dir), limit)
            .await
        {
            Ok(()) => op_dir
                .read_volume_size()
                .map_err(|e| MaintError::Transfer(TransferError::Io(e))),
            Err(e) => Err(typed(&op_dir, e)),
        };
        finish(op_dir, done).await
    }

    /// Removes every maintenance container of this Hub's (by the labels
    /// [`HUB_LABEL`] and `openseat.role`) that this object made or whose
    /// maker is gone ([`MAKER_LABEL`], C134(4)), but those of operations
    /// under way, whatever its state: at the Hub's start, before
    /// any maintenance runs, and in housekeeping (C116(3), C120(2)).
    ///
    /// A pass stops counting only what was counted when it listed and that
    /// it found gone (C127(1)): one the list does not show, or one it
    /// removed. What was counted while the pass ran, and a container the
    /// list shows that it skipped as under way, stay counted with their
    /// busy trees. A create that had no answer (no id) stays counted until
    /// a list made once the create's time limit has passed since it was
    /// counted still does not show it: until then the runtime may still
    /// make it. One it cannot remove is counted (C122(5)), also when this
    /// process did not leave it (a restart): when its state says it may
    /// run, what its command acts on is busy, or else the trees it mounts
    /// (all of the kind's trees when `list` names none). Returns the names
    /// removed and those that could not be, each with why.
    pub async fn remove_left_over(&self) -> Result<LeftOvers, MaintError> {
        let before: BTreeSet<String> = self.state().left.keys().cloned().collect();
        let listed_at = Instant::now();
        let listed = self
            .client
            .list(HUB_LABEL, &self.hub)
            .await
            .map_err(MaintError::Api)?;
        let mut out = LeftOvers::default();
        // Names and ids: what the list showed, and what was removed of it.
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut gone: BTreeSet<String> = BTreeSet::new();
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
            // Another object's, whose process lives: not this one's to
            // remove (C134(4)), and not counted here.
            let maker = container.labels.get(MAKER_LABEL).map(String::as_str);
            if maker != Some(self.maker.as_str())
                && !maker_gone(maker, &self.proc_root, &self.signal)
            {
                out.others.push(shown);
                continue;
            }
            seen.insert(shown.clone());
            seen.insert(container.id.clone());
            if self.state().running.contains(&shown) {
                continue;
            }
            match self.client.delete(&container.id).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => {
                    gone.insert(shown.clone());
                    gone.insert(container.id.clone());
                    out.removed.push(shown);
                }
                Err(e) => {
                    kept.push((
                        shown.clone(),
                        Left {
                            id: Some(container.id.clone()),
                            busy: if may_run(container.state.as_deref()) {
                                busy_of_listed(&container.command, &container.mounts)
                            } else {
                                Vec::new()
                            },
                            since: Instant::now(),
                        },
                    ));
                    out.kept.push((shown, e.to_string()));
                }
            }
        }
        let create_limit = self.client.time_limit(Call::Create);
        let mut state = self.state();
        state.left.retain(|name, left| {
            if !before.contains(name) {
                return true;
            }
            let id = left.id.as_ref();
            if seen.contains(name) || id.is_some_and(|id| seen.contains(id)) {
                return !(gone.contains(name) || id.is_some_and(|id| gone.contains(id)));
            }
            // Not listed: gone, but a create without an answer may still be
            // made until its time limit has passed.
            id.is_none() && listed_at < left.since + create_limit
        });
        for (name, found) in kept {
            // What this process knew of it already stays, the trees of both.
            let entry = state.left.entry(name).or_insert(Left {
                id: None,
                busy: Vec::new(),
                since: found.since,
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
pub(super) fn may_run(state: Option<&str>) -> bool {
    !matches!(
        state,
        Some("created" | "configured" | "initialized" | "exited" | "stopped")
    )
}

/// The trees of the kind a container that may run keeps busy: the targets
/// of its mounts under `data`, `transfer`, the runtime root and the volumes'
/// directory; every tree
/// of the kind when it names none (C122(5): not known is all).
fn busy_trees(mounts: &[String]) -> Vec<PathBuf> {
    let ours: Vec<PathBuf> = mounts
        .iter()
        .filter(|m| {
            [
                format!("{DATA_ROOT}/data/"),
                format!("{DATA_ROOT}/transfer/"),
                format!("{RUN_ROOT}/"),
                format!("{}/", spec::VOLUMES_DIR),
            ]
            .iter()
            .any(|root| m.starts_with(root.as_str()))
                || m.as_str() == spec::VOLUMES_DIR
        })
        .map(PathBuf::from)
        .collect();
    if ours.is_empty() {
        vec![
            PathBuf::from(format!("{DATA_ROOT}/data")),
            PathBuf::from(format!("{DATA_ROOT}/transfer")),
            PathBuf::from(RUN_ROOT),
            PathBuf::from(spec::VOLUMES_DIR),
        ]
    } else {
        ours
    }
}

/// What a listed maintenance container that may run keeps busy (C127(5)):
/// what its command (`maint <op> ...`) acts on, and its archive's
/// operation directory, when each is an absolute path with no `..` within
/// a tree it mounts; else the trees it mounts ([`busy_trees`]).
fn busy_of_listed(command: &[String], mounts: &[String]) -> Vec<PathBuf> {
    let mounted = busy_trees(mounts);
    let fits = |p: &Path| {
        p.is_absolute()
            && p.components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
            && mounts.iter().any(|m| p.starts_with(m))
            && mounted.iter().any(|m| p.starts_with(m))
    };
    let path = |i: usize| command.get(i).map(PathBuf::from);
    let parent = |i: usize| path(i).and_then(|p| p.parent().map(Path::to_path_buf));
    let targets: Option<Vec<PathBuf>> = match command.get(..2) {
        Some([maint, op]) if maint == "maint" => match op.as_str() {
            "mkdir" | "check-dir" | "owns" | "empty" | "clear" | "finish-build" | "make-volume"
            | "confirm-volume" | "remove-volume" => path(2).map(|p| vec![p]),
            "check-volumes" => path(2).map(|volumes| {
                let ids = command.iter().skip(3).step_by(2);
                ids.map(|id| volumes.join(id)).collect()
            }),
            "measure-volume" => path(2).zip(parent(4)).map(|(t, a)| vec![t, a]),
            "remove" => match (path(2), command.get(3)) {
                (Some(tree), Some(name)) if is_name(name) => Some(vec![tree.join(name)]),
                _ => None,
            },
            "pack" | "measure" => path(2).zip(parent(3)).map(|(t, a)| vec![t, a]),
            "unpack" => path(3).zip(parent(2)).map(|(t, a)| vec![t, a]),
            _ => None,
        },
        _ => None,
    };
    match targets {
        Some(targets) if !targets.is_empty() && targets.iter().all(|t| fits(t)) => targets,
        _ => mounted,
    }
}

/// What [`Maint::remove_left_over`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeftOvers {
    pub removed: Vec<String>,
    pub kept: Vec<(String, String)>,
    /// Those of another maintenance object whose process lives: left to
    /// it (C134(4)).
    pub others: Vec<String>,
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

/// A failure of `pack`, `unpack` or `measure` as its type: a refusal of
/// the tree or the archive by the archive's rules, as maintenance wrote it
/// into the operation directory, names the entry; a full disk is the
/// writing side's, never the tree's refusal (C139(4), C142(5)).
fn typed(op_dir: &OpDir, e: MaintError) -> MaintError {
    match e {
        MaintError::Failed {
            op,
            tree,
            status: 1,
            memory,
        } => match op_dir.read_refusal() {
            Some(refusal) => MaintError::Transfer(TransferError::Refused(refusal)),
            None => MaintError::Failed {
                op,
                tree,
                status: 1,
                memory,
            },
        },
        MaintError::Failed { status, .. }
            if status == i32::from(openseat_shim::archive::PACK_NO_SPACE) =>
        {
            MaintError::Transfer(TransferError::Io(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "maintenance found the disk or a quota full",
            )))
        }
        e => e,
    }
}

#[cfg(test)]
mod maker_tests {
    use super::*;
    use crate::podman::lifetime::Presence;

    /// [C134(4)] A maker is gone only on a positive answer: another start
    /// time at its pid, or no such process; one not seen under `/proc`
    /// that the signal cannot place either may live. A label that cannot
    /// be read counts as gone.
    #[test]
    fn a_maker_is_gone_only_on_a_positive_answer() {
        let proc = tempfile::tempdir().unwrap();
        let d = proc.path().join("77");
        std::fs::create_dir(&d).unwrap();
        let mut fields = vec!["S".to_owned()];
        fields.extend((0..18).map(|_| "0".to_owned()));
        fields.push("900".to_owned());
        std::fs::write(d.join("stat"), format!("77 (hub) {}", fields.join(" "))).unwrap();
        let answer = |p: Presence| -> crate::podman::lifetime::Signal { Arc::new(move |_| p) };
        let gone = |v: Option<&str>, p: Presence| maker_gone(v, proc.path(), &answer(p));
        assert!(!gone(Some("77-900-0badc0de"), Presence::NoSuch));
        assert!(gone(Some("77-901-0badc0de"), Presence::There));
        assert!(gone(Some("78-900-0badc0de"), Presence::NoSuch));
        assert!(!gone(Some("78-900-0badc0de"), Presence::There));
        assert!(!gone(Some("78-900-0badc0de"), Presence::Unknown));
        assert!(gone(None, Presence::There));
        assert!(gone(Some("x-y"), Presence::There));
        // This process's own maker lives.
        let mine = new_maker();
        assert!(!maker_gone(
            Some(&mine),
            Path::new("/proc"),
            &crate::podman::lifetime::kill_zero()
        ));
    }
}
