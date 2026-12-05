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
//! starts it, waits for it within a time limit and deletes it. A container
//! that cannot be deleted is [`MaintError::LeftOver`]: it counts against
//! the cap of containers of an entry (C116(3)) until [`Maint::remove_left_over`]
//! removes it at the Hub's next start.
//!
//! A caller runs maintenance on a tree only when no other container of the
//! Hub has that tree mounted (§3 "File work without root").
//!
//! **The end of a maintenance container.** Its exit status is Podman's
//! answer to `wait` (0 done; 1 refused or failed; 2 not understood; for
//! the operation [`MaintOp::Exists`] and [`MaintOp::IsEmpty`], 0 and 1
//! are answers). The shim's `maint` mode writes no exit record, and with
//! the log driver `none` what it writes to standard error is not kept: a
//! refusal shows only as status 1. If a record is ever read for a
//! maintenance container, it is the shim's own (C118(1)): the container
//! runs no content, and mounts no directory content can write at that
//! time. A record read from an instance's or a run's directory is not:
//! see [`claims`].

use std::collections::BTreeMap;
use std::fmt;
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::time::Duration;

use openseat_shim::Limits;
use openseat_shim::exit::{self, ExitRecord};
use openseat_types::id::SpaceId;

use crate::podman::api::{ApiError, Client};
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
        }
    }

    fn names(&self) -> Vec<&str> {
        match self {
            Tree::Category(_) | Tree::Space(_) | Tree::Bundles(_) => Vec::new(),
            Tree::Bundle(_, bundle) => vec![bundle],
            Tree::Env(name) | Tree::Run(name) | Tree::RunTree(name, _) | Tree::RunDir(name) => {
                vec![name]
            }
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
    /// Whether the directory `name` in the tree is there: status 0 or 1
    /// (empty or not), 2 when it cannot be opened as a directory (missing,
    /// or something else). The tree is mounted read-only.
    Exists { name: String },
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
            MaintOp::Exists { .. } | MaintOp::IsEmpty => "empty",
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
            MaintOp::Exists { .. } | MaintOp::IsEmpty | MaintOp::Pack { .. }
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
        MaintOp::Exists { name } => args.push(entry(name)?),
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
    /// A call failed; the container was never made or has been deleted.
    Api(ApiError),
    /// The container did not end within its time limit; it was deleted.
    TimedOut { name: String, limit: Duration },
    /// A container may be left: it could not be deleted. It holds no
    /// content and is removed at the Hub's next start
    /// ([`Maint::remove_left_over`]); until then it counts against the
    /// cap of containers of the entry (C116(3)). `status` is how it ended,
    /// when it did.
    LeftOver {
        name: String,
        status: Option<i32>,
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
}

impl fmt::Display for MaintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MaintError::Plan(why) => write!(f, "maintenance was not started: {why}"),
            MaintError::Api(e) => write!(f, "maintenance failed: {e}"),
            MaintError::TimedOut { name, limit } => write!(
                f,
                "the maintenance container `{name}` did not end within {} s and was deleted",
                limit.as_secs()
            ),
            MaintError::LeftOver { name, message, .. } => write!(
                f,
                "the maintenance container `{name}` may be left: {message}; it is removed at the \
                 Hub's next start"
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
        }
    }
}

impl std::error::Error for MaintError {}

impl From<TransferError> for MaintError {
    fn from(e: TransferError) -> Self {
        MaintError::Transfer(e)
    }
}

/// Maintenance on one backend: the runtime's client, the image, the Hub's
/// installation id and the held `transfer` directory.
#[derive(Debug)]
pub struct Maint {
    client: Client,
    image: MaintImage,
    hub: String,
    limits: MaintLimits,
    transfer: Transfer,
}

impl Maint {
    /// `hub` is the Hub's installation id, the value of the label
    /// [`HUB_LABEL`] on every container of the Hub's.
    pub fn new(
        client: Client,
        image: MaintImage,
        hub: String,
        limits: MaintLimits,
        transfer: Transfer,
    ) -> Maint {
        Maint {
            client,
            image,
            hub,
            limits,
            transfer,
        }
    }

    /// The held `transfer` directory.
    pub fn transfer(&self) -> &Transfer {
        &self.transfer
    }

    /// The container's plan for `op` on `tree`, with `op_dir` if the
    /// operation needs one; checked by `spec::check` when it is made.
    pub fn plan(
        &self,
        op: &MaintOp,
        tree: &Tree,
        op_dir: Option<&OpDir>,
    ) -> Result<ContainerPlan, MaintError> {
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

    /// Runs `op` on `tree` in a maintenance container, with `op_dir`
    /// mounted if the operation needs one, and waits for it at most
    /// `limit`. The container is deleted however it ends; what cannot be
    /// deleted is [`MaintError::LeftOver`]. Returns how it ended: the exit
    /// status from Podman's `wait`, and nothing else (the shim's `maint`
    /// mode writes no record; see the module). The status is not judged
    /// here: 1 is an answer for [`MaintOp::Exists`] and
    /// [`MaintOp::IsEmpty`].
    pub async fn run(
        &self,
        op: &MaintOp,
        tree: &Tree,
        op_dir: Option<&OpDir>,
        limit: Duration,
    ) -> Result<ExitRecord, MaintError> {
        let plan = self.plan(op, tree, op_dir)?;
        let name = plan.name.clone();
        let created = match self.client.create(&plan).await {
            Ok(created) => created,
            Err(ApiError::LeftOver { name, message }) => {
                return Err(MaintError::LeftOver {
                    name,
                    status: None,
                    message,
                });
            }
            // The runtime may or may not have made it: deleted by name.
            Err(
                e @ (ApiError::Timeout { .. } | ApiError::Unavailable(_) | ApiError::Decode(_)),
            ) => {
                return Err(self.delete(&name, None, MaintError::Api(e)).await);
            }
            Err(e) => return Err(MaintError::Api(e)),
        };
        let id = created.id;
        if let Err(e) = self.client.start(&id).await {
            return Err(self.delete(&id, None, MaintError::Api(e)).await);
        }
        let status = match self.client.wait(&id, limit).await {
            Ok(status) => status,
            Err(ApiError::Timeout { .. }) => {
                let timed_out = MaintError::TimedOut {
                    name: name.clone(),
                    limit,
                };
                return Err(self.delete(&id, None, timed_out).await);
            }
            Err(e) => return Err(self.delete(&id, None, MaintError::Api(e)).await),
        };
        match self.client.delete(&id).await {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => Ok(ExitRecord {
                status: Some(status),
                ..ExitRecord::default()
            }),
            Err(e) => Err(MaintError::LeftOver {
                name,
                status: Some(status),
                message: format!("it ended with status {status}, but deleting it failed: {e}"),
            }),
        }
    }

    /// Deletes the container `id` (an id or a name) after `failure`;
    /// `failure` itself when that worked, [`MaintError::LeftOver`] when not.
    async fn delete(&self, id: &str, status: Option<i32>, failure: MaintError) -> MaintError {
        match self.client.delete(id).await {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => failure,
            Err(e) => MaintError::LeftOver {
                name: id.to_owned(),
                status,
                message: format!("{failure}; deleting the container failed: {e}"),
            },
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

    /// Into the runtime's tree: the Hub's tree `from` is archived into a
    /// new operation directory ([`transfer::from_hub`]), and maintenance
    /// unpacks it into `tree`, which must be there and empty, giving every
    /// entry to the container-side `uid` and `gid`. The operation directory
    /// is removed with its archive afterwards, whatever the outcome; on a
    /// failure, what was unpacked is left in `tree` for the caller to
    /// remove (by its parent).
    pub async fn cross_in(
        &self,
        from: &std::path::Path,
        tree: &Tree,
        (uid, gid): (u32, u32),
        limits: Limits,
        limit: Duration,
    ) -> Result<openseat_shim::Summary, MaintError> {
        let op_dir = OpDir::make(&self.transfer).map_err(TransferError::Io)?;
        let done = async {
            let summary = transfer::from_hub(&op_dir, from, limits)?;
            self.run_ok(
                &MaintOp::Unpack { uid, gid, limits },
                tree,
                Some(&op_dir),
                limit,
            )
            .await?;
            Ok(summary)
        }
        .await;
        finish(op_dir, done)
    }

    /// Out of the runtime's tree: maintenance archives `tree` into a new
    /// operation directory by the archive's rules, and the Hub unpacks it
    /// into its own empty directory `into`, checking it again
    /// ([`transfer::to_hub`]). The operation directory is removed with its
    /// archive afterwards, whatever the outcome.
    pub async fn cross_out(
        &self,
        tree: &Tree,
        into: &std::path::Path,
        limits: Limits,
        limit: Duration,
    ) -> Result<openseat_shim::Summary, MaintError> {
        let op_dir = OpDir::make(&self.transfer).map_err(TransferError::Io)?;
        let done = async {
            self.run_ok(&MaintOp::Pack { limits }, tree, Some(&op_dir), limit)
                .await?;
            Ok(transfer::to_hub(&op_dir, into, limits)?)
        }
        .await;
        finish(op_dir, done)
    }

    /// Removes every maintenance container of this Hub's (by the labels
    /// [`HUB_LABEL`] and `openseat.role`), whatever its state: at the
    /// Hub's start, before any maintenance runs, what a failed clean-up
    /// left (C116(3)). Returns the names removed and those that could not
    /// be, each with why.
    pub async fn remove_left_over(&self) -> Result<LeftOvers, MaintError> {
        let listed = self
            .client
            .list(HUB_LABEL, &self.hub)
            .await
            .map_err(MaintError::Api)?;
        let mut out = LeftOvers::default();
        for container in listed {
            if container.labels.get(spec::ROLE_LABEL).map(String::as_str)
                != Some(Role::Maint.as_str())
            {
                continue;
            }
            let shown = container
                .names
                .first()
                .cloned()
                .unwrap_or_else(|| container.id.clone());
            match self.client.delete(&container.id).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => out.removed.push(shown),
                Err(e) => out.kept.push((shown, e.to_string())),
            }
        }
        Ok(out)
    }
}

/// What [`Maint::remove_left_over`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeftOvers {
    pub removed: Vec<String>,
    pub kept: Vec<(String, String)>,
}

/// Removes the operation directory after a crossing; its failure counts
/// only when the crossing itself succeeded.
fn finish<T>(op_dir: OpDir, done: Result<T, MaintError>) -> Result<T, MaintError> {
    let removed = op_dir.remove();
    let value = done?;
    removed.map_err(|e| MaintError::Transfer(TransferError::Io(e)))?;
    Ok(value)
}

/// Reads the exit record `name` (normally `exit`) in the directory `dir`
/// as claims (C94, C118(1)), through the shim library's
/// [`exit::read_claims`]: relative to the held descriptor, without
/// following a link or blocking, only a regular file owned by `owner` (the
/// host id the record's writer runs as), of at most 4 KiB. Anything it
/// refuses, and a record that is not there, is `None`: no record, never an
/// error.
///
/// Which of two cases a caller is in:
///
/// *   An instance's or a run's runtime directory: the record is a claim
///     **of the space**, not a fact. Another container of the same space
///     that still runs can change it. The exit status always comes from
///     Podman's own answer (`wait`, `inspect`), never from here; a claim
///     that a time limit ended the command is believed only when the
///     Hub's own clock says it had passed; nothing that reaches beyond the
///     space rests on a claim. [`describe_end`] keeps to that.
/// *   A maintenance container: it runs only the shim and mounts nothing
///     content can write at the time, so a record there would be the
///     shim's own. (The shim's `maint` mode writes none today.)
pub fn claims(dir: BorrowedFd<'_>, name: &str, owner: u32) -> Option<ExitRecord> {
    exit::read_claims(dir, name, owner).ok()
}

/// How a container ended, described from Podman's exit status and, at
/// most as claims, the record: the status is always Podman's (`status`);
/// the signal, the kills for memory and the deadline are copied from the
/// claims as they are, for the caller to report as claims; `deadline` is
/// kept only when `deadline_passed` (the Hub's own clock) agrees.
pub fn describe_end(
    status: Option<i32>,
    claims: Option<ExitRecord>,
    deadline_passed: bool,
) -> ExitRecord {
    let claims = claims.unwrap_or_default();
    ExitRecord {
        status,
        signal: claims.signal,
        oom_kills: claims.oom_kills,
        deadline: claims.deadline && deadline_passed,
        failed: claims.failed,
    }
}
