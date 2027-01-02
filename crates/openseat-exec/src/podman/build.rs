//! Environments on the `podman` kind (piece 4.3-G, C8, C87, C138).
//!
//! An environment is built in place, in `data/envs/<key>`, inside the
//! image its key names, by build containers of the role `build`:
//!
//! 1.  Refused at once: a hold for replacing (nothing is ever moved aside
//!     on this kind, C138(5)), R (C108), a content type's own build steps,
//!     a space whose removal began (C138(9)).
//! 2.  Under the key's lock, kept by a [`Lease`] that every blocking
//!     removal shares, so that a removal whose caller went away still
//!     ends with the lock held (C133(2), C138(8)): `taking_up` first
//!     (C129(2)); then what a build of the key that was cut off left is
//!     put right (its note).
//! 3.  The image id must be in the runtime's storage: a gone image is
//!     `backend.image_missing`, for a reuse too (C138(5)).
//! 4.  A finished environment is reused when the Hub's record of it is
//!     there and maintenance finds its tree finished (the runtime user's,
//!     0555). Only "not there" forgets the record and builds again; a
//!     record that cannot be read, or any other answer, is an error that
//!     removes nothing (C138(2)).
//! 5.  The build takes a turn from the Hub's build slots and its own
//!     container id: the lowest of `build_uids` that no build of this
//!     process holds and that no build before a restart may still use
//!     (the ids of notes and of build containers, reserved until the
//!     housekeeping removed them). A note (`building-<key>.json` in the
//!     Hub's `<data dir>/podman-envs`, written to the disk) names the
//!     build, its id and its space.
//! 6.  The Hub writes the build's project (the lockfile, the project file
//!     of a `uv.lock`, the launch scripts, and the environment file of each
//!     step) into a directory of its own, and maintenance unpacks it into
//!     the scratch tree `data/envs/build-<id>`, given to the build's id.
//!     Maintenance makes `data/envs/<key>` the build's, 0755.
//! 7.  The build's directory `<RUN_ROOT>/b/<name>`, mounted read-only,
//!     holds two sockets the Hub listens on (C91's entries: the runtime
//!     user and the build's host id may pass): `p`, the proxy (`shim relay`
//!     listens on `127.0.0.1:3128` and carries each connection to it, C8),
//!     and `l`, the build's log: the shim connects to it and the Hub
//!     writes what comes into the build's log file and passes the lines on
//!     to the caller as they come; it never reads the log whole. Of much
//!     output the beginning and the end are kept (`logs::BUILD_ENDS`),
//!     with a line for what was left out between them (C138(1)).
//!     The scratch tree and the environment are the only places the build
//!     may write; no file of the Hub's is mounted writable.
//! 8.  One build container per step, labelled with the build, its id and
//!     its space, each compared with its plan before it starts, waited for
//!     within what is left of `builds.timeout`, and deleted.
//! 9.  Maintenance's `finish-build` checks the tree (the walk's limits)
//!     and makes it the runtime user's and read-only (C87). Then the Hub
//!     writes its record (to the disk).
//!
//! A failure, or a caller that went away, discards what the build made
//! (its containers, confirmed gone; the environment's tree, the scratch
//! tree, the build's directories), by a task that keeps the key's lock and
//! the build's slot to its end; the build's id is given back only when all
//! of it is gone, and its note only then removed (C138(8)). What could not
//! be removed stays named by the note, for the heal and the housekeeping.
//!
//! Only the cache strategy `none` exists, so every build has a cache of
//! its own in its scratch tree.

use super::{Live, PodmanBackend, lock, translate};
use crate::backend::{EnvKind, EnvironmentRef, EnvironmentSpec, LogSink, ReplaceCheck, io_error};
use crate::build_proxy::BuildProxy;
use crate::env::{self, BuildInputs, BuildJob, EnvRecord, lock_hosts, python_uv};
use crate::logs::{BUILD_ENDS, LATER, LEFT_OUT};
use crate::podman::api::ApiError;
use crate::podman::maint::{self, MaintError, MaintOp, RUNTIME_ID, Tree};
use crate::podman::spec::{
    Category, ContainerPlan, DATA_ROOT, HUB_LABEL, MAKER_LABEL, Mount, Net, ROLE_LABEL, RUN_ROOT,
    Role,
};
use crate::podman::{drift, ids, images, rundir};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::SpaceId;
use openseat_types::paths::BUILD_RELAY_PORT;
use openseat_types::podman::Trees;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The label of a build container that holds its build's id.
pub const BUILD_LABEL: &str = "openseat.build";
/// The label of a build container that holds its container id.
pub const BUILD_UID_LABEL: &str = "openseat.build-uid";
/// What the names of a build's container, socket directory and log begin
/// with.
pub const BUILD_PREFIX: &str = "openseat-build-";
/// What the scratch tree of a build is named after, in `data/envs`.
pub const SCRATCH_PREFIX: &str = "build-";
/// The Hub's directory of its records and notes of environments on this
/// kind, in its data directory: never mounted in a container.
pub const RECORDS_DIR: &str = "podman-envs";
/// The Hub's directory of the projects of builds under way, in its data
/// directory.
pub const PROJECTS_DIR: &str = "podman-builds";
/// The name of the proxy's socket in the build's directory.
pub const PROXY_SOCKET: &str = "p";
/// The name of the log's socket in the build's directory.
pub const LOG_SOCKET: &str = "l";
/// The longest line passed on; a longer one is passed on in pieces.
const LOG_LINE: usize = 8192;
/// The most connections to the log's socket served at once.
const LOG_CONNECTIONS: usize = 8;
/// How long `finish-build`, the crossing of a project and each removal
/// may take.
pub const TREE_LIMIT: Duration = Duration::from_secs(600);
/// What a build container waits after its stop signal.
const BUILD_STOP: Duration = Duration::from_secs(10);

/// What the Hub keeps of an environment of this kind: the record every
/// kind keeps, and the image it was built in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodmanRecord {
    #[serde(flatten)]
    pub record: EnvRecord,
    pub image: String,
}

/// The note of a build under way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildNote {
    pub key: String,
    /// The build's id, in its names.
    pub build: String,
    /// Its container id.
    pub uid: u32,
    /// The space the build is for (C138(9)).
    #[serde(default)]
    pub space: Option<SpaceId>,
}

impl BuildNote {
    /// The name of the build's socket directory and log; its containers'
    /// names add the step's number.
    pub fn name(&self) -> String {
        format!("{BUILD_PREFIX}{}", self.build)
    }

    /// The scratch tree's name in `data/envs`.
    pub fn scratch(&self) -> String {
        format!("{SCRATCH_PREFIX}{}", self.build)
    }
}

/// An id of `build_uids` the probes hold; given back when dropped.
pub struct UidLoan {
    builds: Arc<Builds>,
    pub uid: u32,
}

impl Drop for UidLoan {
    fn drop(&mut self) {
        self.builds.give_back(self.uid);
    }
}

/// The builds of one entry of the kind.
#[derive(Debug, Default)]
pub struct Builds {
    /// One build or removal of a key at a time. Entries are kept.
    keys: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The container ids builds of this process hold, until their
    /// containers are confirmed gone and their clean-up ended.
    uids: Mutex<BTreeSet<u32>>,
    /// The ids builds before this process may still use (named by a note
    /// or by a build container), reserved until the housekeeping removed
    /// what they name; `None` until read.
    left: Mutex<Option<BTreeSet<u32>>>,
    /// The build containers of this process that are made and whose
    /// delete was not seen to go through, by name: housekeeping leaves
    /// them.
    pub running: Mutex<BTreeSet<String>>,
    /// The sweep of builds' leftovers and the start of a build exclude
    /// each other (C139(8)): a build holds it to read from before its note
    /// is written until its directories are made and it ended; the sweep
    /// of directories takes it to write, and skips its pass while a build
    /// holds it.
    pub sweep: Arc<tokio::sync::RwLock<()>>,
    /// The passes of the sweep skipped in a row because a build held
    /// [`Builds::sweep`] (R17).
    pub skipped_sweeps: std::sync::atomic::AtomicU32,
}

/// After this many passes skipped in a row, the sweep waits for the builds
/// under way, at most [`SWEEP_WAIT`], instead of skipping again: builds that
/// overlap without end do not starve it (R17). Builds that begin
/// meanwhile wait behind it.
pub const SWEEP_SKIPS: u32 = 6;

/// How long a sweep that skipped [`SWEEP_SKIPS`] passes waits.
pub const SWEEP_WAIT: Duration = Duration::from_secs(120);

impl Builds {
    fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.keys).entry(key.to_owned()).or_default().clone()
    }

    /// Whether a build or removal of `key` holds its lock now.
    fn key_busy(&self, key: &str) -> bool {
        self.key_lock(key).try_lock().is_err()
    }

    /// The lowest id of `range` no build holds and none may still use.
    pub fn take_uid(&self, (first, last): (u32, u32)) -> Option<u32> {
        let left = lock(&self.left).clone().unwrap_or_default();
        let mut held = lock(&self.uids);
        let uid = (first..=last).find(|u| !held.contains(u) && !left.contains(u))?;
        held.insert(uid);
        Some(uid)
    }

    /// An id for the probes shaped as a build (C138(7)): held until the
    /// loan is dropped, as a build's.
    pub fn lend_uid(self: &Arc<Self>, range: (u32, u32)) -> Option<UidLoan> {
        let uid = self.take_uid(range)?;
        Some(UidLoan {
            builds: self.clone(),
            uid,
        })
    }

    /// Lets `uid` go: only once what its build made is gone.
    pub fn give_back(&self, uid: u32) {
        lock(&self.uids).remove(&uid);
        if let Some(left) = lock(&self.left).as_mut() {
            left.remove(&uid);
        }
    }

    /// The ids builds before this process may still use.
    pub fn set_left(&self, left: BTreeSet<u32>) {
        *lock(&self.left) = Some(left);
    }

    fn left_known(&self) -> bool {
        lock(&self.left).is_some()
    }

    /// The ids held now, by builds of this process or reserved.
    pub fn held(&self) -> BTreeSet<u32> {
        let mut all = lock(&self.uids).clone();
        all.extend(lock(&self.left).clone().unwrap_or_default());
        all
    }
}

/// The key's lock, shared by the call that took it and each blocking
/// removal it starts: the lock goes when the last of them ends, so that a
/// removal whose caller went away still keeps it (C133(2), as 4.0-C's).
#[derive(Clone)]
pub struct Lease {
    _held: Arc<tokio::sync::OwnedMutexGuard<()>>,
}

impl Lease {
    async fn take(lock: Arc<tokio::sync::Mutex<()>>) -> Lease {
        Lease {
            _held: Arc::new(lock.lock_owned().await),
        }
    }
}

/// Runs `work` in a task of its own that keeps `lease` to its end; the
/// caller waits for it. A caller that goes away leaves it running.
async fn held<T: Send + 'static>(
    lease: &Lease,
    work: impl Future<Output = T> + Send + 'static,
) -> std::result::Result<T, String> {
    let lease = lease.clone();
    tokio::spawn(async move {
        let out = work.await;
        drop(lease);
        out
    })
    .await
    .map_err(|e| format!("the task ended before its work: {e}"))
}

/// Whether `key` names an environment's tree: 64 lower-case hexadecimal
/// digits, and the number of the claim that built it (C97).
/// A tree name without a claim number: what an earlier release built
/// under. No member builds under such a name any more.
fn is_bare(key: &str) -> bool {
    matches!(openseat_types::paths::parse_tree_name(key), Some((_, None)))
}

pub fn is_key(key: &str) -> bool {
    openseat_types::paths::parse_tree_name(key).is_some()
}

/// The container's path of the environment `key`.
pub fn env_in(key: &str) -> String {
    format!("{DATA_ROOT}/data/envs/{key}")
}

/// R is refused on this kind until the R image of the tests exists (C108).
pub fn r_refused() -> Error {
    Error::new(
        ErrorCode::BackendImageUnusable,
        "R environments are not built on a `podman` backend in this release: no R image has \
         been tried with it yet. Deploy R content on a backend of another kind",
    )
}

/// A content type's own build steps do not run on this kind (C138(10)).
pub fn steps_refused() -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        "this content type runs build steps of its own, and a `podman` backend does not run \
         them in this release. Deploy this content on a backend of another kind",
    )
}

/// What a `podman` backend refuses when a deployment is planned on an
/// image (C138(10)): R (`backend.image_unusable`) and build steps
/// (`plan.tool_unavailable`). Also the rule of a fake kind with images in
/// the deployer's tests.
pub fn plan_refused(
    plan: &openseat_types::plan::EnvironmentPlan,
    steps: &[openseat_types::plan::PlanStep],
) -> Result<()> {
    crate::env::refuse_programs(plan, "podman")?;
    if matches!(plan, openseat_types::plan::EnvironmentPlan::RRenv { .. }) {
        return Err(r_refused());
    }
    if !steps.is_empty() {
        return Err(steps_refused());
    }
    Ok(())
}

/// A hold for replacing is refused: nothing is moved aside on this kind
/// (C138(5)).
pub fn replacing_refused() -> Error {
    Error::new(
        ErrorCode::BackendRuntimeRefused,
        "a `podman` backend never moves an environment aside to build it again in its place: \
         the image's id is in the key, so a new platform is a new key",
    )
}

fn now_secs(left: Duration) -> u64 {
    left.as_secs().max(1)
}

/// Writes `bytes` to `path` whole and to the disk: a new file beside it,
/// synced, renamed, and the directory synced (C138(2)). The new file has a
/// name of this writer's own (`<name>.<pid>-<n>.new`, made exclusively),
/// so that two writers of one file never write into one temporary file
/// (C139(8)); a writer that fails removes its own.
pub fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("a file to write whole has no name"))?;
    let mut tmp_name = name.to_os_string();
    tmp_name.push(format!(".{}-{n}{TEMP_SUFFIX}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// The most a build's scratch tree may hold while a step runs, watched by
/// the shim (C140(2)). No key of the configuration sets it: a choice of
/// this kind, far above what an environment's build needs, against a
/// step that fills the disk.
pub const BUILD_SCRATCH_BYTES: u64 = 16 << 30;

/// The most entries of a build's scratch tree while a step runs.
pub const BUILD_SCRATCH_ENTRIES: u64 = 2_000_000;

/// The end of the name of a file [`write_whole`] is writing.
pub const TEMP_SUFFIX: &str = ".new";

/// A temporary file of another process older than this is left over,
/// whatever its pid says (a pid is used again).
pub const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Whether `file` is what a [`write_whole`] of another process left (R11):
/// never this process's own, which may be under way; another process's
/// only when that process is gone, or the file is older than
/// [`STALE_TEMP_AGE`]. `age` is the file's age, `None` when unknown.
pub fn stale_temp(file: &str, age: Option<std::time::Duration>) -> bool {
    let Some(rest) = file.strip_suffix(TEMP_SUFFIX) else {
        return false;
    };
    let writer = rest
        .rsplit_once('.')
        .and_then(|(_, tag)| tag.split_once('-'))
        .and_then(|(pid, _)| pid.parse::<u32>().ok());
    if writer == Some(std::process::id()) {
        return false;
    }
    if age.is_some_and(|age| age >= STALE_TEMP_AGE) {
        return true;
    }
    let alive = writer
        .and_then(|pid| i32::try_from(pid).ok())
        .is_none_or(|pid| (super::lifetime::kill_zero())(pid) != super::lifetime::Presence::NoSuch);
    !alive
}

fn not_found_ok(r: std::io::Result<()>) -> std::io::Result<()> {
    match r {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Reads a small JSON file: `None` when it is not there; an error when it
/// is there and cannot be read or parsed.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> std::io::Result<Option<T>> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let mut text = String::new();
    file.take(1 << 20).read_to_string(&mut text)?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Error of a record or note that is there and cannot be used: nothing is
/// removed for it (C138(2)).
fn unreadable(what: &str, path: &Path, e: &std::io::Error) -> Error {
    Error::new(
        ErrorCode::BackendRuntimeRefused,
        format!(
            "{what} {} cannot be read ({e}); nothing is removed for it. Look at the file; \
             removing it lets the Hub build the environment again",
            path.display()
        ),
    )
}

/// What a discard needs, without the backend: owned, so that a task of
/// its own runs it to its end.
#[derive(Clone)]
struct Cleanup {
    live: Arc<Live>,
    trees: Trees,
    projects: PathBuf,
    records: PathBuf,
    builds: Arc<Builds>,
}

impl Cleanup {
    /// Removes what the build of `note` made, its containers first and
    /// confirmed gone; the environment's tree too unless `keep_env` (it is
    /// finished). Only when all of it is gone are its note removed and its
    /// id given back (C138(8)).
    async fn discard(&self, note: &BuildNote, keep_env: bool) -> std::result::Result<(), String> {
        let live = &self.live;
        let listed = live
            .client
            .list(BUILD_LABEL, &note.build)
            .await
            .map_err(|e| format!("the build's containers cannot be listed: {e}"))?;
        let mut first: Option<String> = None;
        for c in listed
            .iter()
            .filter(|c| c.labels.get(HUB_LABEL) == Some(&live.hub_label))
        {
            let _ = live.client.kill(&c.id, 9).await;
            match live.client.delete(&c.id).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                Err(e) => {
                    first.get_or_insert(format!("a build container was not deleted: {e}"));
                }
            }
        }
        // Confirmed gone: listed again (C134(1)).
        let again = live
            .client
            .list(BUILD_LABEL, &note.build)
            .await
            .map_err(|e| format!("the build's containers cannot be listed: {e}"))?;
        if again
            .iter()
            .any(|c| c.labels.get(HUB_LABEL) == Some(&live.hub_label))
        {
            first.get_or_insert("a container of the build is still there".to_owned());
        }
        if let Some(why) = first {
            return Err(why);
        }
        let mut entries = vec![note.scratch()];
        if !keep_env {
            entries.insert(0, note.key.clone());
        }
        for entry in entries {
            live.maint
                .run_ok(
                    &MaintOp::Remove { name: entry },
                    &Tree::Category(Category::Envs),
                    None,
                    TREE_LIMIT,
                )
                .await
                .map_err(|e| format!("a tree of the build was not removed: {e}"))?;
        }
        let (trees, name, project) = (
            self.trees.clone(),
            note.name(),
            self.projects.join(&note.build),
        );
        maint::blocking(move || -> std::io::Result<()> {
            rundir::remove(&trees.run_b, &name)?;
            // What a build of an earlier release made there.
            rundir::remove(&trees.run_i, &name)?;
            not_found_ok(std::fs::remove_file(trees.logs.join(format!("{name}.log"))))?;
            match std::fs::remove_dir_all(&project) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("a directory of the build was not removed: {e}"))?;
        let note_path = self.records.join(format!("building-{}.json", note.key));
        not_found_ok(std::fs::remove_file(&note_path))
            .and_then(|()| std::fs::File::open(&self.records)?.sync_all())
            .map_err(|e| format!("the note of the build was not removed: {e}"))?;
        self.builds.give_back(note.uid);
        Ok(())
    }
}

/// Discards a build whose caller went away, in a task that keeps the key's
/// lock and the build's slot to its end.
struct Discard {
    cleanup: Option<Cleanup>,
    note: BuildNote,
    lease: Lease,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Discard {
    /// The build ended on its own path: nothing to do when dropped.
    fn disarm(&mut self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.cleanup = None;
        self.slot.take()
    }
}

impl Drop for Discard {
    fn drop(&mut self) {
        let Some(cleanup) = self.cleanup.take() else {
            return;
        };
        let (note, lease, slot) = (self.note.clone(), self.lease.clone(), self.slot.take());
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            if let Err(why) = cleanup.discard(&note, false).await {
                tracing::warn!(
                    key = %note.key,
                    "what a build that was cut off made is left for its heal: {why}"
                );
            }
            drop(slot);
            drop(lease);
        });
    }
}

/// The build's log: what comes through its socket is written into the
/// Hub's log file and passed on as lines, the beginning as it comes and
/// the end once the build has ended ([`BUILD_ENDS`], C138(1)).
struct LogServer {
    state: Arc<Mutex<LogState>>,
    accept: tokio::task::JoinHandle<()>,
    connections: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

struct LogState {
    file: std::fs::File,
    /// How much of the beginning is kept so far.
    kept: u64,
    /// What came after the beginning: the last [`BUILD_ENDS`]`.tail` of it,
    /// until the build's end.
    end: VecDeque<u8>,
    /// Whether anything was dropped from the front of `end`.
    left_out: bool,
    /// The line at the end of the beginning, of which the rest comes in
    /// `end`: the sink hears it once the build has ended.
    divided: Vec<u8>,
    sink: LogSink,
}

impl LogState {
    fn new(file: std::fs::File, sink: LogSink) -> Self {
        Self {
            file,
            kept: 0,
            end: VecDeque::new(),
            left_out: false,
            divided: Vec::new(),
            sink,
        }
    }

    /// Writes what fits in the beginning, and holds the end of the rest.
    fn take(&mut self, bytes: &[u8], pending: &mut Vec<u8>) {
        use std::io::Write;
        let room = usize::try_from(BUILD_ENDS.head.saturating_sub(self.kept)).unwrap_or(usize::MAX);
        let (head, rest) = bytes.split_at(bytes.len().min(room));
        if !head.is_empty() {
            let _ = self.file.write_all(head);
            self.kept += head.len() as u64;
            pending.extend_from_slice(head);
            self.pass_on(pending);
        }
        if rest.is_empty() {
            return;
        }
        if self.end.is_empty() {
            self.sink.line(LATER);
            self.divided = std::mem::take(pending);
        }
        self.flush(pending);
        let most = BUILD_ENDS.tail as usize;
        let rest = if rest.len() > most {
            self.left_out = true;
            &rest[rest.len() - most..]
        } else {
            rest
        };
        let over = (self.end.len() + rest.len()).saturating_sub(most);
        if over > 0 {
            self.left_out = true;
            self.end.drain(..over);
        }
        self.end.extend(rest);
    }

    /// Passes on the whole lines of `pending`, a long one in pieces.
    fn pass_on(&self, pending: &mut Vec<u8>) {
        while let Some(at) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=at).collect();
            self.sink
                .line(String::from_utf8_lossy(&line[..line.len() - 1]).trim_end_matches('\r'));
        }
        while pending.len() >= LOG_LINE {
            let piece: Vec<u8> = pending.drain(..LOG_LINE).collect();
            self.sink.line(&String::from_utf8_lossy(&piece));
        }
    }

    /// Passes on what is left of a line whose end does not come.
    fn flush(&self, pending: &mut Vec<u8>) {
        if !pending.is_empty() {
            self.sink.line(&String::from_utf8_lossy(pending));
            pending.clear();
        }
    }

    /// The build has ended: the end of its output follows the beginning.
    fn finish(&mut self) {
        use std::io::Write;
        let mut end: Vec<u8> = std::mem::take(&mut self.end).into();
        let mut pending = std::mem::take(&mut self.divided);
        if std::mem::take(&mut self.left_out) {
            // The end begins with a whole line, if it has one.
            if let Some(at) = end.iter().position(|b| *b == b'\n') {
                end.drain(..=at);
            }
            self.flush(&mut pending);
            let _ = self.file.write_all(format!("\n{LEFT_OUT}\n").as_bytes());
            self.sink.line(LEFT_OUT);
        }
        let _ = self.file.write_all(&end);
        for part in end.chunks(64 * 1024) {
            pending.extend_from_slice(part);
            self.pass_on(&mut pending);
        }
        self.flush(&mut pending);
    }
}

impl LogServer {
    fn start(
        listener: std::os::unix::net::UnixListener,
        file: std::fs::File,
        sink: LogSink,
    ) -> std::io::Result<LogServer> {
        use tokio::io::AsyncReadExt;
        listener.set_nonblocking(true)?;
        let listener = tokio::net::UnixListener::from_std(listener)?;
        let state = Arc::new(Mutex::new(LogState::new(file, sink)));
        let kept = state.clone();
        let connections: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::default();
        let held = connections.clone();
        let accept = tokio::spawn(async move {
            let room = Arc::new(tokio::sync::Semaphore::new(LOG_CONNECTIONS));
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                // More than the steps open: closed at once.
                let Ok(permit) = room.clone().try_acquire_owned() else {
                    continue;
                };
                let state = state.clone();
                let task = tokio::spawn(async move {
                    let _permit = permit;
                    let mut pending = Vec::new();
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            // Past the limit the rest is read all the same,
                            // so that the writer is never held up.
                            Ok(n) => lock(&state).take(&buf[..n], &mut pending),
                        }
                    }
                    lock(&state).flush(&mut pending);
                });
                // Only the connections that still run are kept: one that
                // ended leaves no handle behind (C139(8)).
                let mut held = lock(&held);
                held.retain(|t| !t.is_finished());
                held.push(task);
            }
        });
        Ok(LogServer {
            state: kept,
            accept,
            connections,
        })
    }

    /// Stops accepting; what is still connected is read to its end for at
    /// most a few seconds (the containers are gone by now). Then the log
    /// has the end of the output too.
    async fn stop(self) {
        self.accept.abort();
        let tasks = std::mem::take(&mut *lock(&self.connections));
        for task in tasks {
            let abort = task.abort_handle();
            if tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .is_err()
            {
                abort.abort();
            }
        }
        // Its drop finishes the log.
    }
}

/// Also of a build whose caller went away: its log has the end too.
impl Drop for LogServer {
    fn drop(&mut self) {
        self.accept.abort();
        for task in lock(&self.connections).drain(..) {
            task.abort();
        }
        lock(&self.state).finish();
    }
}

impl PodmanBackend {
    /// The lock a build and the sweep of builds' leftovers share
    /// (C139(8)), for tests that hold it as a sweep does.
    #[doc(hidden)]
    pub fn builds_sweep_lock(&self) -> Arc<tokio::sync::RwLock<()>> {
        self.builds.sweep.clone()
    }

    fn records_dir(&self) -> PathBuf {
        self.settings.layout.data_dir().join(RECORDS_DIR)
    }

    fn record_path(&self, key: &str) -> PathBuf {
        self.records_dir().join(format!("{key}.json"))
    }

    fn note_path(&self, key: &str) -> PathBuf {
        self.records_dir().join(format!("building-{key}.json"))
    }

    fn projects_dir(&self) -> PathBuf {
        self.settings.layout.data_dir().join(PROJECTS_DIR)
    }

    fn cleanup(&self, live: &Arc<Live>) -> Cleanup {
        Cleanup {
            live: live.clone(),
            trees: self.host.trees.clone(),
            projects: self.projects_dir(),
            records: self.records_dir(),
            builds: self.builds.clone(),
        }
    }

    /// The Hub's record of the finished environment `key`: `None` when
    /// there is none; an error when it is there and cannot be read, or is
    /// not the key's (C138(2)).
    pub fn env_record(&self, key: &str) -> Result<Option<PodmanRecord>> {
        if !is_key(key) {
            return Ok(None);
        }
        let path = self.record_path(key);
        match read_json::<PodmanRecord>(&path) {
            Ok(Some(r)) if r.record.key == key => Ok(Some(r)),
            Ok(Some(_)) => Err(unreadable(
                "the record of an environment",
                &path,
                &std::io::Error::other("it names another key"),
            )),
            Ok(None) => Ok(None),
            Err(e) => Err(unreadable("the record of an environment", &path, &e)),
        }
    }

    /// The note of a build of `key` under way or cut off.
    fn note(&self, key: &str) -> Result<Option<BuildNote>> {
        note_in(&self.records_dir(), key)
    }

    fn write_note(&self, note: &BuildNote) -> Result<()> {
        let dir = self.records_dir();
        std::fs::create_dir_all(&dir)
            .and_then(|()| {
                write_whole(
                    &self.note_path(&note.key),
                    &serde_json::to_vec(note).unwrap_or_default(),
                )
            })
            .map_err(|e| io_error("cannot write the note of the build", &e))
    }

    fn forget(&self, path: &Path, what: &str) -> Result<()> {
        not_found_ok(std::fs::remove_file(path))
            .and_then(|()| std::fs::File::open(self.records_dir())?.sync_all())
            .map_err(|e| io_error(what, &e))
    }

    /// The keys a build left a note of; an unreadable directory is an
    /// error (C138(8)).
    fn noted_keys(&self) -> Result<Vec<String>> {
        noted_keys_in(&self.records_dir())
    }

    /// The directory of the records, for work that reads it on a thread of
    /// the blocking pool.
    pub(super) fn build_records_dir(&self) -> PathBuf {
        self.records_dir()
    }

    /// Every note, read; an unreadable one is an error.
    fn notes(&self) -> Result<Vec<BuildNote>> {
        let mut out = Vec::new();
        for key in self.noted_keys()? {
            if let Some(note) = self.note(&key)? {
                out.push(note);
            }
        }
        Ok(out)
    }

    /// Removes `name` in `data/envs` by maintenance, in a task that keeps
    /// the key's lock to its end.
    async fn remove_env_entry(&self, lease: &Lease, live: &Arc<Live>, name: &str) -> Result<()> {
        let (live2, name2) = (live.clone(), name.to_owned());
        held(lease, async move {
            live2
                .maint
                .run_ok(
                    &MaintOp::Remove { name: name2 },
                    &Tree::Category(Category::Envs),
                    None,
                    TREE_LIMIT,
                )
                .await
        })
        .await
        .map_err(|why| Error::new(ErrorCode::BackendRuntimeRefused, why))?
        .map_err(|e| self.maint_error("an environment's tree", e))
    }

    /// One maintenance operation of a build, in a task that keeps the key's
    /// lock to its end: a caller that goes away never cuts one short.
    async fn maint_held(
        &self,
        lease: &Lease,
        live: &Arc<Live>,
        op: MaintOp,
        tree: Tree,
        limit: Duration,
    ) -> std::result::Result<maint::Finished, MaintError> {
        let live = live.clone();
        held(lease, async move {
            live.maint.run(&op, &tree, None, limit).await
        })
        .await
        .map_err(MaintError::Plan)?
    }

    async fn maint_held_ok(
        &self,
        lease: &Lease,
        live: &Arc<Live>,
        op: MaintOp,
        tree: Tree,
        limit: Duration,
    ) -> std::result::Result<(), MaintError> {
        let word = op.word();
        let path = tree.path();
        let ended = self.maint_held(lease, live, op, tree, limit).await?;
        match ended.status {
            Some(0) => Ok(()),
            _ => Err(MaintError::failed(word, path, ended)),
        }
    }

    /// Puts right what a cut-off build of `key` left. Under the key's
    /// lock. A finished environment (its record there) is kept; one that
    /// cannot be read is an error that removes nothing (C138(2)).
    async fn heal_locked(&self, key: &str, lease: &Lease) -> Result<()> {
        let Some(note) = self.note(key)? else {
            return Ok(());
        };
        let live = self.live()?;
        let finished = self.env_record(key)?.is_some();
        let cleanup = self.cleanup(&live);
        held(lease, async move { cleanup.discard(&note, finished).await })
            .await
            .and_then(|r| r)
            .map_err(|why| {
                Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!("what a build of the environment left could not be removed: {why}"),
                )
            })
    }

    pub(super) async fn heal_key(&self, key: &str) -> Result<()> {
        if !is_key(key) {
            return Ok(());
        }
        let lease = Lease::take(self.builds.key_lock(key)).await;
        self.heal_locked(key, &lease).await
    }

    /// [`PodmanBackend::heal_key`] for each noted key under a bare name
    /// (no claim number) that an earlier release left: at the Hub's
    /// start, once. A claimed tree's note may be another member's build
    /// and is never touched here.
    pub(super) async fn heal_bare(&self) -> Vec<(String, Error)> {
        let keys = match self.noted_keys() {
            Ok(keys) => keys,
            Err(e) => return vec![(String::new(), e)],
        };
        let mut failed = Vec::new();
        for key in keys.into_iter().filter(|k| is_bare(k)) {
            if let Err(e) = self.heal_key(&key).await {
                failed.push((key, e));
            }
        }
        failed
    }

    /// The removal of an environment the Hub asks for (C133): unused, under
    /// the key's lock kept to the end. Asked of a backend that is not
    /// established, it is an error, never a success without looking
    /// (C138(9)).
    pub(super) async fn remove_env(
        &self,
        key: &str,
        still_unused: Option<ReplaceCheck>,
    ) -> Result<()> {
        let live = self.live()?;
        if !is_key(key) {
            return Ok(());
        }
        let lease = Lease::take(self.builds.key_lock(key)).await;
        if let Some(check) = &still_unused {
            check.run().await?;
        }
        self.heal_locked(key, &lease).await?;
        // The record first, once it was read: a tree partly removed is
        // never believed.
        if self.env_record(key)?.is_some() {
            self.forget(
                &self.record_path(key),
                "cannot remove an environment's record",
            )?;
        }
        self.remove_env_entry(&lease, &live, key).await
    }

    /// The record of the image `id` (C138(4)): looked at again through the
    /// configured images when there is none.
    async fn image_record_of(&self, id: &str) -> Result<images::ImageRecord> {
        let dir = self.settings.layout.data_dir().join(images::IMAGES_DIR);
        let read = |dir: &Path| {
            images::read_record(dir, id)
                .map_err(|why| Error::new(ErrorCode::BackendRuntimeRefused, why))
        };
        if let Some(record) = read(&dir)? {
            return Ok(record);
        }
        crate::backend::Backend::images(self).await?;
        read(&dir)?.ok_or_else(|| {
            Error::new(
                ErrorCode::BackendImageMissing,
                format!(
                    "the image `{id}` has no record on the backend `{}`: no `[[images]]` entry \
                     refers to it now, and it was never examined. Deploy again so that an image \
                     is chosen anew",
                    self.settings.name
                ),
            )
        })
    }

    /// Reserves, once per process, the ids builds before it may still use
    /// (C138(8)): those of notes and of build containers. Before any id is
    /// lent, also to the probes (C138(7)): a listing that fails is an
    /// error, never "nothing left".
    pub(super) async fn reserve_left(&self, client: &crate::podman::api::Client) -> Result<()> {
        if self.builds.left_known() {
            return Ok(());
        }
        let left = self.left_uids(client).await?;
        self.builds.set_left(left);
        Ok(())
    }

    /// The ids notes and build containers name.
    async fn left_uids(&self, client: &crate::podman::api::Client) -> Result<BTreeSet<u32>> {
        let mut left: BTreeSet<u32> = self.notes()?.iter().map(|n| n.uid).collect();
        let listed = client
            .list(ROLE_LABEL, "build")
            .await
            .map_err(|e| self.api_error("the build containers cannot be listed", &e))?;
        left.extend(
            listed
                .iter()
                .filter_map(|c| c.labels.get(BUILD_UID_LABEL)?.parse::<u32>().ok()),
        );
        Ok(left)
    }

    pub(super) async fn prepare_env(
        &self,
        spec: EnvironmentSpec,
        sink: LogSink,
    ) -> Result<EnvironmentRef> {
        let image = spec.image.clone().ok_or_else(|| {
            crate::error::unsupported_here(
                "an environment on a `podman` backend is built inside an image, and its plan \
                 names none",
            )
        })?;
        if spec.before_replacing.is_some() {
            return Err(replacing_refused());
        }
        if spec.kind == EnvKind::RRenv {
            return Err(r_refused());
        }
        if !spec.steps.is_empty() {
            return Err(steps_refused());
        }
        if !is_key(&spec.key) {
            return Err(Error::new(
                ErrorCode::BackendRuntimeRefused,
                "an environment key is 64 hexadecimal digits",
            ));
        }
        let live = self.live()?;
        self.not_removing(spec.space_id)?;
        let key = spec.key.clone();
        let lease = Lease::take(self.builds.key_lock(&key)).await;
        if let Some(taking_up) = &spec.taking_up {
            taking_up.run().await?;
        }
        self.heal_locked(&key, &lease).await?;
        // The image id: gone is said, for a reuse too (C138(5)).
        // Whether a keep tag was removed after the look (C148(3)).
        let seen = self.keep_seen();
        let found = live
            .client
            .image_inspect(&image)
            .await
            .map_err(|e| match e {
                // Said absent like a start's (C141(3)).
                ApiError::Status { code: 404, .. } => {
                    let mut gone = self.image_gone(&image);
                    gone.message = format!("this environment's image: {}", gone.message);
                    gone
                }
                e => self.api_error("cannot inspect the environment's image", &e),
            })?;
        self.image_here(&found.id);
        // The id is kept from the moment it is chosen, before the build
        // starts (C141(1)).
        // Held until the build ends: the pass leaves the tag meanwhile.
        let _kept = self.keep_now(&live, &found, seen).await?;
        let path = self.settings.layout.environment(&key);
        if self.env_record(&key)?.is_some() {
            let finished = self
                .maint_held(
                    &lease,
                    &live,
                    MaintOp::HasDir {
                        name: key.clone(),
                        uid: RUNTIME_ID,
                        gid: RUNTIME_ID,
                        mode: 0o555,
                    },
                    Tree::Category(Category::Envs),
                    crate::podman::trees::SHORT_LIMIT,
                )
                .await
                .map_err(|e| self.maint_error("an environment's tree", e))?;
            match finished.status {
                Some(maint::status::AS_ASKED) => {
                    return Ok(EnvironmentRef {
                        key,
                        path,
                        reused: true,
                    });
                }
                // Not there: the record is forgotten and the environment
                // built again.
                Some(maint::status::NOTHING) => {
                    self.forget(
                        &self.record_path(&key),
                        "cannot remove an environment's record",
                    )?;
                }
                // Anything else removes nothing (C138(2)).
                status => {
                    return Err(Error::new(
                        ErrorCode::BackendRuntimeRefused,
                        format!(
                            "the finished environment {key} could not be checked (maintenance \
                             answered {}); nothing is removed. Look at `data/envs/{key}` on the \
                             backend's host",
                            status.map_or("no status".to_owned(), |s| format!("status {s}"))
                        ),
                    ));
                }
            }
        }
        let record = self.image_record_of(&image).await?;
        let platform = record.verdict.result().map_err(|why| {
            Error::new(
                ErrorCode::BackendImageUnusable,
                format!("the image `{}` cannot be used: {why}", record.entry.name),
            )
        })?;
        self.reserve_left(&live.client).await?;
        let slot = self.settings.slots.take_owned().await.map_err(|_| {
            Error::new(
                ErrorCode::BackendRuntimeRefused,
                "the build slots are closed",
            )
        })?;
        let uid = self
            .builds
            .take_uid(self.settings.podman.build_uids)
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::BackendUidsExhausted,
                    format!(
                        "every id of `build_uids` of the backend `{}` is held by a build, or by \
                         what a build before a restart left until the housekeeping removed it; \
                         wait for one to end, or widen the range",
                        self.settings.name
                    ),
                )
            })?;
        let note = BuildNote {
            key: key.clone(),
            build: spec.build_id.to_string(),
            uid,
            space: Some(spec.space_id),
        };
        // No sweep of leftovers while this build's note and directories
        // are made and used (C139(8)).
        let sweep_held = self.builds.sweep.clone().read_owned().await;
        if let Err(e) = self.write_note(&note) {
            self.builds.give_back(uid);
            return Err(e);
        }
        // A caller that goes away leaves the discard to a task that keeps
        // the key's lock and the slot to its end.
        let mut guard = Discard {
            cleanup: Some(self.cleanup(&live)),
            note: note.clone(),
            lease: lease.clone(),
            slot: Some(slot),
        };
        let built = self
            .build_in(&live, &lease, &spec, &record, &found, &note, &sink)
            .await;
        drop(sweep_held);
        let outcome = match built {
            Ok(()) => {
                let record = PodmanRecord {
                    record: EnvRecord {
                        key: key.clone(),
                        kind: spec.kind,
                        platform,
                        interpreter: spec.interpreter.clone(),
                        private_space_id: spec.private_space_id,
                        built_at: env::now_millis(),
                    },
                    image: image.clone(),
                };
                std::fs::create_dir_all(self.records_dir())
                    .and_then(|()| {
                        write_whole(
                            &self.record_path(&key),
                            &serde_json::to_vec(&record).unwrap_or_default(),
                        )
                    })
                    .map_err(|e| io_error("cannot write the environment's record", &e))
            }
            Err(e) => Err(e),
        };
        let slot = guard.disarm();
        let finished = outcome.is_ok();
        let cleanup = self.cleanup(&live);
        let note2 = note.clone();
        // What the build no longer needs (finished), or all it made; the
        // slot and the id go only after it (C138(8)).
        let cleaned = held(&lease, async move {
            let done = cleanup.discard(&note2, finished).await;
            drop(slot);
            done
        })
        .await
        .and_then(|r| r);
        if let Err(why) = &cleaned {
            tracing::warn!(
                backend = %self.settings.name,
                key = %key,
                "what the build made is left for its heal and the housekeeping: {why}"
            );
        }
        outcome?;
        Ok(EnvironmentRef {
            key,
            path,
            reused: false,
        })
    }

    /// The build itself, steps 6 to 9 of the module's list.
    #[allow(clippy::too_many_arguments)]
    async fn build_in(
        &self,
        live: &Arc<Live>,
        lease: &Lease,
        spec: &EnvironmentSpec,
        image: &images::ImageRecord,
        found: &crate::podman::api::ImageInspect,
        note: &BuildNote,
        sink: &LogSink,
    ) -> Result<()> {
        let started = Instant::now();
        let timeout = self.settings.builds.timeout;
        let text = env::read_lockfile(&spec.lockfile)?;
        let info = lock_hosts::read(spec.kind, &text)?;
        info.check(&self.settings.builds.allowed_hosts)?;
        let mut settings = self.settings.builds.clone();
        // The tool of the id's record, never today's configuration
        // (C138(4)).
        settings.uv = image
            .entry
            .tools
            .get("uv")
            .map(|dir| dir.join("uv"))
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::BackendImageUnusable,
                    format!(
                        "the image `{}` has no tool `uv`, which builds its Python environments",
                        image.entry.name
                    ),
                )
            })?;
        let host_uid =
            ids::host_id(&live.info.host.id_mappings.uidmap, note.uid).ok_or_else(|| {
                Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!(
                        "the build's id {} is outside the runtime user's mapping",
                        note.uid
                    ),
                )
            })?;
        // The project, written by the Hub into its own directory.
        let project = self.projects_dir().join(&note.build);
        let _ = std::fs::remove_dir_all(&project);
        for dir in ["cache", "home", "tmp", "project", "scripts"] {
            std::fs::create_dir_all(project.join(dir))
                .map_err(|e| io_error("cannot make the build's project directory", &e))?;
        }
        let scratch_in = format!("{DATA_ROOT}/data/envs/{}", note.scratch());
        let env_in = env_in(&spec.key);
        let name = note.name();
        let log = self.host.trees.logs.join(format!("{name}.log"));
        let sockets_in = format!("{RUN_ROOT}/b/{name}");
        let inputs = BuildInputs {
            spec,
            info: &info,
            lockfile_text: &text,
            env_dir: Path::new(&env_in),
            build_dir: &project,
            log: &log,
            proxy_port: BUILD_RELAY_PORT,
            settings: &settings,
        };
        let job: BuildJob = python_uv::job(&inputs)?;
        let scripts = &settings.python_scripts;
        for (file, body) in scripts {
            let plain = !file.is_empty()
                && file != "."
                && file != ".."
                && !file.contains(['/', '\\', '\0']);
            if !plain {
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!("`{file}` is not a file name"),
                ));
            }
            std::fs::write(project.join("scripts").join(file), body)
                .map_err(|e| io_error("cannot write the launch scripts", &e))?;
        }
        let pairs = vec![(project.to_string_lossy().into_owned(), scratch_in.clone())];
        let mut steps: Vec<Vec<String>> = job
            .steps
            .iter()
            .map(|step| {
                std::iter::once(step.program.to_string_lossy().into_owned())
                    .chain(step.args.iter().map(|a| translate(&pairs, a)))
                    .collect()
            })
            .collect();
        if !scripts.is_empty() {
            steps.push(vec![
                spec.interpreter.path.to_string_lossy().into_owned(),
                "-I".to_owned(),
                "-c".to_owned(),
                "import shutil, sys; shutil.copytree(sys.argv[1], sys.argv[2])".to_owned(),
                format!("{scratch_in}/scripts"),
                format!("{env_in}/{}", env::SCRIPT_DIR),
            ]);
        }
        let step_env: BTreeMap<String, String> = job
            .env
            .iter()
            .map(|(k, v)| (k.clone(), translate(&pairs, v)))
            .collect();
        // The environment file of each step, in the scratch tree: the shim
        // reads and removes it, and no directory of the Hub's is writable
        // in the build (C138(1)).
        {
            let dir = rustix::fs::open(
                &project,
                rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .map_err(|e| io_error("cannot open the build's project directory", &e.into()))?;
            for number in 0..steps.len() {
                openseat_shim::envfile::write(
                    dir.as_fd(),
                    &format!("env-{number}"),
                    &step_env,
                    0o600,
                )
                .map_err(|e| io_error("cannot write the build's environment file", &e))?;
            }
        }
        let work_dir = translate(&pairs, &job.workdir.to_string_lossy());

        // The trees: what an earlier build that left no record made goes,
        // the scratch tree is the build's with the project in it, the
        // environment's is the build's and empty.
        self.remove_env_entry(lease, live, &spec.key).await?;
        self.remove_env_entry(lease, live, &note.scratch()).await?;
        let envs = Tree::Category(Category::Envs);
        for (entry, mode) in [(note.scratch(), 0o700), (spec.key.clone(), 0o755)] {
            self.maint_held_ok(
                lease,
                live,
                MaintOp::Mkdir {
                    name: entry,
                    uid: note.uid,
                    gid: note.uid,
                    mode,
                },
                envs.clone(),
                crate::podman::trees::SHORT_LIMIT,
            )
            .await
            .map_err(|e| self.maint_error("the build's trees", e))?;
            if mode == 0o700 {
                let (live2, project2, tree, owner, limits) = (
                    live.clone(),
                    project.clone(),
                    Tree::Env(note.scratch()),
                    (note.uid, note.uid),
                    self.settings.bundle_limits,
                );
                held(lease, async move {
                    live2
                        .maint
                        .cross_in(&project2, &tree, owner, limits, TREE_LIMIT)
                        .await
                })
                .await
                .map_err(|why| Error::new(ErrorCode::BackendRuntimeRefused, why))?
                .map_err(|e| self.maint_error("the build's project", e))?;
            }
        }
        // The build's directory with its two sockets, and the log.
        let (run_b, runtime_uid) = (self.host.trees.run_b.clone(), live.runtime.0);
        let (made_name, made_log) = (name.clone(), log.clone());
        type Sockets = (
            std::os::unix::net::UnixListener,
            std::os::unix::net::UnixListener,
            std::fs::File,
        );
        let (proxy_listener, log_listener, log_file) =
            maint::blocking(move || -> std::io::Result<Sockets> {
                use std::os::unix::fs::OpenOptionsExt;
                let _ = std::fs::remove_file(&made_log);
                let file = std::fs::OpenOptions::new()
                    .append(true)
                    .create_new(true)
                    .mode(0o640)
                    .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                    .open(&made_log)?;
                let _ = rundir::remove(&run_b, &made_name);
                rundir::make_socket_dir(&run_b, &made_name, runtime_uid, host_uid)?;
                let dir = run_b.join(&made_name);
                let proxy = std::os::unix::net::UnixListener::bind(dir.join(PROXY_SOCKET))?;
                rundir::open_socket_to(&dir, PROXY_SOCKET, host_uid)?;
                let log = std::os::unix::net::UnixListener::bind(dir.join(LOG_SOCKET))?;
                rundir::open_socket_to(&dir, LOG_SOCKET, host_uid)?;
                Ok((proxy, log, file))
            })
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
            .map_err(|e| self.owner_io_error("cannot make the build's directories", &e))?;
        let proxy =
            BuildProxy::serve_unix(settings.allowed_hosts.clone(), log.clone(), proxy_listener)
                .map_err(|e| io_error("cannot start the build's proxy", &e))?;
        let log_server = LogServer::start(log_listener, log_file, sink.clone())
            .map_err(|e| io_error("cannot serve the build's log", &e))?;
        sink.line(&format!(
            "building environment {} ({}) with {} {} in the image `{}`",
            spec.key,
            spec.kind.as_str(),
            spec.interpreter.path.display(),
            spec.interpreter.version,
            image.entry.name
        ));
        let image_env = super::image_env(&found.config.env);
        let memory = self.settings.build_limits.memory_bytes;
        let mut outcome = Ok(());
        let mut failed = None;
        for (number, command) in steps.iter().enumerate() {
            let Some(left) = timeout.checked_sub(started.elapsed()) else {
                outcome = Err(timed_out(timeout));
                break;
            };
            if let Err(e) = self.not_removing(spec.space_id) {
                outcome = Err(e);
                break;
            }
            let mut shim_args: Vec<String> = [
                "relay".to_owned(),
                "--socket".to_owned(),
                format!("{sockets_in}/{PROXY_SOCKET}"),
                "--port".to_owned(),
                BUILD_RELAY_PORT.to_string(),
                "--log".to_owned(),
                format!("{sockets_in}/{LOG_SOCKET}"),
                "--env".to_owned(),
                format!("{scratch_in}/env-{number}"),
                "--deadline".to_owned(),
                now_secs(left).to_string(),
                // The build's scratch tree, watched while it runs (C140(2)).
                "--watch".to_owned(),
                openseat_shim::watch::Watched {
                    max_bytes: BUILD_SCRATCH_BYTES,
                    max_entries: BUILD_SCRATCH_ENTRIES,
                    path: PathBuf::from(&scratch_in),
                }
                .to_arg(),
                "--".to_owned(),
            ]
            .to_vec();
            shim_args.extend(command.iter().cloned());
            let same = |path: String, writable: bool| Mount {
                source: path.clone().into(),
                target: path.into(),
                writable,
            };
            let plan = ContainerPlan {
                role: Role::Build,
                name: format!("{name}-{number}"),
                image_id: found.id.clone(),
                user: (note.uid, note.uid),
                work_dir: PathBuf::from(&work_dir),
                image_env: image_env.clone(),
                // Writable: the environment being made and the build's
                // own scratch tree, nothing else (C138(1)).
                mounts: vec![
                    same(env_in.clone(), true),
                    same(scratch_in.clone(), true),
                    same(sockets_in.clone(), false),
                ],
                volumes: Default::default(),
                tmp_bytes: super::tmp_bytes(memory),
                limits: self.settings.build_limits,
                network: Net::None,
                labels: BTreeMap::from([
                    (HUB_LABEL.to_owned(), live.hub_label.clone()),
                    (MAKER_LABEL.to_owned(), self.maker.clone()),
                    (BUILD_LABEL.to_owned(), note.build.clone()),
                    (BUILD_UID_LABEL.to_owned(), note.uid.to_string()),
                    (super::SPACE_LABEL.to_owned(), spec.space_id.to_string()),
                ]),
                shim_args,
                stop_timeout: BUILD_STOP,
                capabilities: Vec::new(),
            };
            match self.run_step(live, &plan, left).await {
                Ok(0) => {}
                // The status the shim gives when it ends a step for its
                // scratch tree; a step may also exit with it by itself, and
                // a build step has no exit record the Hub reads (C138(1)
                // mounts nothing else writable). So the message claims
                // neither, keeps the status, and names the log, where the
                // shim says it when it was the limit (C157(3)).
                Ok(code) if code == i32::from(openseat_shim::watch::TREE_LIMIT_STATUS) => {
                    outcome = Err(Error::new(
                        ErrorCode::RestorePackageBuildFailed,
                        format!(
                            "step {} of the build ended with status {code}. The backend gives this \
                             status to a step whose scratch tree grew past {} or {} entries, \
                             and then says so in the build's log (\"a tree of the run is past \
                             its limit\"); without that line, the step exited with {code} by \
                             itself",
                            number + 1,
                            openseat_types::units::ByteSize::from_bytes(BUILD_SCRATCH_BYTES),
                            BUILD_SCRATCH_ENTRIES
                        ),
                    ));
                    break;
                }
                Ok(code) if code == 137 && started.elapsed() >= timeout => {
                    outcome = Err(timed_out(timeout));
                    break;
                }
                Ok(code) => {
                    failed = Some((number, code));
                    break;
                }
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        let report = proxy.stop().await;
        log_server.stop().await;
        outcome?;
        // The end of the log is there once its server has stopped.
        if let Some((number, code)) = failed {
            let tail = env::log_tail(&log, 4096);
            return Err(env::classify_failure(number, Some(code), &tail, &report));
        }
        self.maint_held_ok(
            lease,
            live,
            MaintOp::FinishBuild,
            Tree::Env(spec.key.clone()),
            TREE_LIMIT,
        )
        .await
        .map_err(|e| {
            let e = self.maint_error("the environment's tree", e);
            Error::new(
                ErrorCode::RestorePackageBuildFailed,
                format!(
                    "the environment could not be finished; it breaks the rules of a finished \
                     tree or could not be made read-only: {}",
                    e.message
                ),
            )
        })
    }

    /// One build container: made, compared with its plan, started,
    /// waited for within `left`, and deleted. Its exit status. A container
    /// whose delete did not go through is left to the housekeeping, which
    /// tries again (C138(8)).
    async fn run_step(&self, live: &Live, plan: &ContainerPlan, left: Duration) -> Result<i32> {
        lock(&self.builds.running).insert(plan.name.clone());
        let created = match live.client.create(plan).await {
            Ok(created) => created,
            Err(e) => {
                if matches!(e, ApiError::LeftOver { .. }) {
                    let _ = live.client.delete(&plan.name).await;
                }
                lock(&self.builds.running).remove(&plan.name);
                // A `404` is asked of the image, as for starts and runs
                // (C141(3), IF2).
                return Err(self
                    .create_error(&live.client, "the build's container was not made", plan, &e)
                    .await);
            }
        };
        let outcome = async {
            live.client
                .init(&created.id)
                .await
                .map_err(|e| self.api_error("the build's container was not initialised", &e))?;
            let found = live
                .client
                .inspect(&created.id)
                .await
                .map_err(|e| self.api_error("the build's container cannot be inspected", &e))?;
            let differences =
                drift::differences(&found, &live.info, plan, &live.service, live.setup);
            if !differences.is_empty() {
                let shown: Vec<String> = differences.iter().map(ToString::to_string).collect();
                tracing::warn!(
                    backend = %self.settings.name,
                    "the runtime made the build's container other than asked: {}",
                    shown.join("; ")
                );
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    "the runtime made the build's container other than asked, and it was \
                     deleted before it started (the Hub's log has the values)",
                ));
            }
            live.client
                .start(&created.id)
                .await
                .map_err(|e| self.api_error("the build's container was not started", &e))?;
            // The shim ends the command at its deadline; the wait allows
            // for its grace and the container's end.
            let limit = left + Duration::from_secs(30);
            match live.client.wait(&created.id, limit).await {
                Ok(code) => Ok(code),
                Err(ApiError::Timeout { .. }) => {
                    let _ = live.client.kill(&created.id, 9).await;
                    Err(timed_out(self.settings.builds.timeout))
                }
                Err(e) => Err(self.api_error("the build's container", &e)),
            }
        }
        .await;
        let deleted = live.client.delete(&created.id).await;
        // Never held past this call: one whose delete failed is the
        // housekeeping's to delete (C138(8)).
        lock(&self.builds.running).remove(&plan.name);
        match deleted {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
            Err(e) => tracing::warn!(
                backend = %self.settings.name,
                "the build container {} was not deleted; the housekeeping tries again: {e}",
                plan.name
            ),
        }
        outcome
    }

    /// `platform_changed` on this kind: never true (C138(5)). The image's
    /// id is in the key, so a new platform is a new key; a gone image is
    /// `backend.image_missing` at the next build or start.
    pub(super) fn env_platform_changed(&self, key: &str) -> Option<bool> {
        match self.env_record(key) {
            Ok(Some(_)) => Some(false),
            _ => None,
        }
    }

    /// Whether housekeeping leaves the build container `name`.
    pub(super) fn build_held(&self, name: &str) -> bool {
        lock(&self.builds.running).contains(name)
    }

    /// What of the space `space` builds still hold (C138(9)): the notes
    /// that name it (a build under way or what one left: its scratch
    /// tree, its containers). An unreadable note is an error. A note of an
    /// earlier release names no space: it may be any space's, and counts
    /// until it is healed (C139(5)).
    pub(super) fn builds_of_space(&self, space: SpaceId) -> Result<Vec<String>> {
        Ok(self
            .notes()?
            .into_iter()
            .filter(|n| n.space.is_none_or(|s| s == space))
            .map(|n| n.name())
            .collect())
    }

    /// The housekeeping of builds (C138(8)): build containers this object
    /// holds no more, or whose maker is gone, deleted (again, where a
    /// delete failed); the notes of builds no call holds healed (their
    /// scratch trees with them); the Hub's directories of builds that no
    /// note names removed; the ids builds before a restart may still use
    /// read anew. The first error of the pass is its answer; an unreadable
    /// note or listing is one, never "nothing to do".
    pub(super) async fn builds_housekeeping(&self, live: &Live) -> Option<Error> {
        let mut first: Option<Error> = None;
        let listed = match live.client.list(ROLE_LABEL, "build").await {
            Ok(listed) => listed,
            Err(e) => return Some(self.api_error("the build containers cannot be listed", &e)),
        };
        for container in listed
            .iter()
            .filter(|c| c.labels.get(HUB_LABEL) == Some(&live.hub_label))
        {
            let name = super::shown_name(container);
            let maker = container.labels.get(MAKER_LABEL).map(String::as_str);
            let mine = maker == Some(self.maker.as_str());
            let gone = !mine
                && maint::maker_gone(
                    maker,
                    Path::new("/proc"),
                    &crate::podman::lifetime::kill_zero(),
                );
            if (mine && !self.build_held(&name)) || gone {
                let _ = live.client.kill(&container.id, 9).await;
                match live.client.delete(&container.id).await {
                    Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                    Err(e) => {
                        first.get_or_insert(self.api_error("a build's container", &e));
                    }
                }
            }
        }
        // Notes of builds no call holds: healed now.
        match self.noted_keys() {
            Ok(keys) => {
                for key in keys {
                    // A tree with a claim number may be the build of
                    // another member on this shared directory: it is put
                    // right only by the removal that retention or the
                    // start's release asks for (C147(1)).
                    if !is_bare(&key) || self.builds.key_busy(&key) {
                        continue;
                    }
                    if let Err(e) = self.heal_key(&key).await {
                        first.get_or_insert(e);
                    }
                }
            }
            Err(e) => {
                first.get_or_insert(e);
            }
        }
        // The Hub's own directories of builds no note names and no call
        // holds: projects, socket directories, logs; never while a build
        // is under way (C139(8)): its pass is skipped, and the next one
        // sweeps.
        let sweeping = match self.builds.sweep.clone().try_write_owned() {
            Ok(held) => Some(held),
            Err(_) if self.builds.skipped_sweeps.load(Ordering::Relaxed) >= SWEEP_SKIPS => {
                tokio::time::timeout(SWEEP_WAIT, self.builds.sweep.clone().write_owned())
                    .await
                    .ok()
            }
            Err(_) => None,
        };
        if sweeping.is_some() {
            self.builds.skipped_sweeps.store(0, Ordering::Relaxed);
        } else {
            let skipped = self.builds.skipped_sweeps.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::info!(
                backend = %self.name(),
                skipped,
                "the sweep of builds' leftovers is skipped while a build is under way"
            );
        }
        match sweeping.as_ref().map(|_| self.notes()) {
            None => {}
            Some(Ok(notes)) => {
                let named: BTreeSet<String> = notes.iter().map(|n| n.build.clone()).collect();
                let busy: BTreeSet<String> = lock(&self.builds.keys)
                    .iter()
                    .filter(|(_, l)| l.try_lock().is_err())
                    .map(|(k, _)| k.clone())
                    .collect();
                let held_builds: BTreeSet<String> = notes
                    .iter()
                    .filter(|n| busy.contains(&n.key))
                    .map(|n| n.build.clone())
                    .collect();
                let (projects, trees) = (self.projects_dir(), self.host.trees.clone());
                let swept = maint::blocking(move || -> std::io::Result<()> {
                    for build in crate::hub_dir::list(&projects)? {
                        if !named.contains(&build) && !held_builds.contains(&build) {
                            crate::hub_dir::remove(&projects, &build)?;
                        }
                    }
                    for dir in crate::hub_dir::list(&trees.run_b)? {
                        let Some(build) = dir.strip_prefix(BUILD_PREFIX) else {
                            continue;
                        };
                        if !named.contains(build) {
                            rundir::remove(&trees.run_b, &dir)?;
                        }
                    }
                    for file in crate::hub_dir::list(&trees.logs)? {
                        let Some(build) = file
                            .strip_prefix(BUILD_PREFIX)
                            .and_then(|f| f.strip_suffix(".log"))
                        else {
                            continue;
                        };
                        if !named.contains(build) {
                            not_found_ok(std::fs::remove_file(trees.logs.join(&file)))?;
                        }
                    }
                    Ok(())
                })
                .await;
                match swept {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        first.get_or_insert(io_error("cannot sweep the builds' directories", &e));
                    }
                    Err(e) => {
                        first.get_or_insert(self.maint_error("the builds' directories", e));
                    }
                }
            }
            Some(Err(e)) => {
                first.get_or_insert(e);
            }
        }
        drop(sweeping);
        // What a write cut short left beside the records: never a write
        // of this process's, which may be under way (C139(8)).
        if let Ok(files) = crate::hub_dir::list(&self.records_dir()) {
            for file in &files {
                let path = self.records_dir().join(file);
                let age = std::fs::symlink_metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|m| m.elapsed().ok());
                if stale_temp(file, age) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        // The ids builds before this process may still use, read anew.
        match self.left_uids(&live.client).await {
            Ok(left) => {
                let mine = lock(&self.builds.uids).clone();
                self.builds
                    .set_left(left.difference(&mine).copied().collect());
            }
            Err(e) => {
                first.get_or_insert(e);
            }
        }
        first
    }
}

fn timed_out(timeout: Duration) -> Error {
    Error::new(
        ErrorCode::RestoreTimeout,
        format!(
            "the build did not finish within {} seconds. Raise the build time limit, or look at \
             the build log for what it was doing",
            timeout.as_secs()
        ),
    )
}

/// The note of a build of `key` in the records directory `dir`.
fn note_in(dir: &Path, key: &str) -> Result<Option<BuildNote>> {
    let path = dir.join(format!("building-{key}.json"));
    match read_json::<BuildNote>(&path) {
        Ok(Some(n)) if n.key == key && maint::is_name(&n.build) => Ok(Some(n)),
        Ok(Some(_)) => Err(unreadable(
            "the note of a build",
            &path,
            &std::io::Error::other("it names another key or build"),
        )),
        Ok(None) => Ok(None),
        Err(e) => Err(unreadable("the note of a build", &path, &e)),
    }
}

/// The keys that have a note of a build in `dir`.
fn noted_keys_in(dir: &Path) -> Result<Vec<String>> {
    Ok(crate::hub_dir::list(dir)
        .map_err(|e| io_error("cannot list the notes of builds", &e))?
        .into_iter()
        .filter_map(|f| {
            f.strip_prefix("building-")
                .and_then(|r| r.strip_suffix(".json"))
                .map(str::to_owned)
        })
        .filter(|k| is_key(k))
        .collect())
}

/// Each note of a build in `dir` that cannot be read, said as its error
/// says it (C139(5)).
pub(super) fn unreadable_build_notes_in(dir: &Path) -> Vec<String> {
    match noted_keys_in(dir) {
        Err(e) => vec![e.message],
        Ok(keys) => keys
            .iter()
            .filter_map(|k| note_in(dir, k).err().map(|e| e.message))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [C139(8)] A build's log server keeps no handle of a connection
    /// that ended: a build that connects and closes again and again does
    /// not grow the Hub's memory.
    #[tokio::test]
    async fn the_log_server_keeps_no_handle_of_an_ended_connection() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("l");
        let listener = std::os::unix::net::UnixListener::bind(&at).unwrap();
        let file = std::fs::File::create(dir.path().join("log")).unwrap();
        let server = LogServer::start(listener, file, LogSink::discard()).unwrap();
        for _ in 0..500 {
            let mut c = tokio::net::UnixStream::connect(&at).await.unwrap();
            use tokio::io::AsyncWriteExt;
            let _ = c.write_all(b"x\n").await;
            drop(c);
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut c = tokio::net::UnixStream::connect(&at).await.unwrap();
        use tokio::io::AsyncWriteExt;
        c.write_all(b"last\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let kept = lock(&server.connections).len();
        assert!(kept <= LOG_CONNECTIONS + 1, "{kept} handles kept");
        drop(c);
        server.stop().await;
    }

    /// [C139(8)] Two writers of one file write their own temporary files,
    /// and the sweep never takes this process's own.
    #[test]
    fn writers_of_one_file_have_temporary_files_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.json");
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let text = format!("{{\"writer\": {i}, \"pad\": \"{}\"}}", "x".repeat(4096));
                    for _ in 0..50 {
                        write_whole(&path, text.as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let read: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(read["writer"].is_u64());
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("image.json")]);
        let mine = format!("image.json.{}-7.new", std::process::id());
        assert!(!stale_temp(&mine, None));
        assert!(!stale_temp(&mine, Some(STALE_TEMP_AGE * 2)));
        // R11: another process's, while it lives, only when old.
        let parent = format!("image.json.{}-7.new", std::os::unix::process::parent_id());
        assert!(!stale_temp(&parent, None));
        assert!(!stale_temp(
            &parent,
            Some(std::time::Duration::from_secs(5))
        ));
        assert!(stale_temp(&parent, Some(STALE_TEMP_AGE)));
        // A process that is gone: at once. The largest pid is never one.
        assert!(stale_temp(&format!("image.json.{}-7.new", i32::MAX), None));
        // No pid to look at: only when old.
        assert!(!stale_temp("image.new", None));
        assert!(stale_temp("image.new", Some(STALE_TEMP_AGE)));
        assert!(!stale_temp("image.json", Some(STALE_TEMP_AGE)));
    }

    #[test]
    fn a_builds_id_is_the_lowest_free_one() {
        let builds = Builds::default();
        assert_eq!(builds.take_uid((10, 12)), Some(10));
        assert_eq!(builds.take_uid((10, 12)), Some(11));
        builds.give_back(10);
        assert_eq!(builds.take_uid((10, 12)), Some(10));
        assert_eq!(builds.take_uid((10, 12)), Some(12));
        assert_eq!(builds.take_uid((10, 12)), None);
    }

    /// [C138(8)] The ids builds before a restart may still use are not
    /// taken until they are let go.
    #[test]
    fn the_ids_a_build_before_a_restart_left_are_reserved() {
        let builds = Builds::default();
        builds.set_left(BTreeSet::from([10, 11]));
        assert_eq!(builds.take_uid((10, 12)), Some(12));
        assert_eq!(builds.take_uid((10, 12)), None);
        builds.give_back(11);
        assert_eq!(builds.take_uid((10, 12)), Some(11));
    }

    #[test]
    fn keys_are_64_hexadecimal_digits() {
        assert!(is_key(&"ab".repeat(32)));
        assert!(!is_key(&"AB".repeat(32)));
        assert!(!is_key("ab"));
    }

    /// [C138(1)] The beginning and the end of the build's output are kept
    /// and passed on, with one line for what was left out between them.
    #[test]
    fn the_log_is_cut_at_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let (sink, lines) = LogSink::collect();
        let mut state = LogState::new(std::fs::File::create(&path).unwrap(), sink);
        let mut pending = Vec::new();
        state.take(b"first\nsec", &mut pending);
        state.take(b"ond\n", &mut pending);
        let chunk = vec![b'x'; 1 << 20];
        for _ in 0..15 {
            state.take(&chunk, &mut pending);
        }
        state.take(b"\nnever kept\n", &mut pending);
        for _ in 0..20 {
            state.take(&chunk, &mut pending);
        }
        state.take(b"\nerror: the last line\n", &mut pending);
        let most = BUILD_ENDS.head + BUILD_ENDS.tail + 200;
        assert!(state.end.len() as u64 <= BUILD_ENDS.tail);
        state.finish();
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size <= most, "{size}");
        let text = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(text.starts_with("first\nsecond\n"));
        assert!(text.ends_with("error: the last line\n"));
        assert_eq!(text.matches(LEFT_OUT).count(), 1);
        assert!(!text.contains("never kept"));
        let lines = lines.lock().unwrap();
        assert_eq!(lines[..2], ["first", "second"]);
        assert_eq!(lines.last().unwrap(), "error: the last line");
        assert_eq!(lines.iter().filter(|l| *l == LEFT_OUT).count(), 1);
        assert!(lines.iter().all(|l| l.len() <= LOG_LINE));
    }

    /// A build whose caller went away: the log has the end of the output
    /// too.
    #[tokio::test]
    async fn the_log_of_a_build_that_was_cut_off_has_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let (at, path) = (dir.path().join("l"), dir.path().join("log"));
        let listener = std::os::unix::net::UnixListener::bind(&at).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        let server = LogServer::start(listener, file, LogSink::discard()).unwrap();
        let mut c = tokio::net::UnixStream::connect(&at).await.unwrap();
        use tokio::io::AsyncWriteExt;
        let text = [vec![b'x'; 20 << 20], b"\nthe end\n".to_vec()].concat();
        c.write_all(&text).await.unwrap();
        let began = std::time::Instant::now();
        while !lock(&server.state)
            .end
            .iter()
            .copied()
            .rev()
            .take(8)
            .eq(b"\ndne eht".iter().copied())
        {
            assert!(began.elapsed() < Duration::from_secs(20));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(server);
        let kept = std::fs::read(&path).unwrap();
        assert!(kept.ends_with(b"\nthe end\n"), "{}", kept.len());
    }

    /// The line at the end of the beginning is heard whole when nothing is
    /// left out.
    #[test]
    fn a_line_over_the_end_of_the_beginning_is_not_divided() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let (sink, lines) = LogSink::collect();
        let mut state = LogState::new(std::fs::File::create(&path).unwrap(), sink);
        let mut pending = Vec::new();
        let line = [vec![b'y'; 99], vec![b'\n']].concat();
        let all = line.repeat((15 << 20) / 100);
        for part in all.chunks(64 * 1024) {
            state.take(part, &mut pending);
        }
        state.flush(&mut pending);
        state.finish();
        let lines = lines.lock().unwrap();
        let odd: Vec<_> = (lines.iter())
            .filter(|l| *l != LATER && l.len() != 99)
            .collect();
        assert!(odd.is_empty(), "{odd:?}");
        assert_eq!(lines.len(), all.len() / 100 + 1);
    }

    /// Output a little over the beginning is kept whole.
    #[test]
    fn a_log_that_fits_is_kept_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let mut state = LogState::new(std::fs::File::create(&path).unwrap(), LogSink::discard());
        let mut pending = Vec::new();
        let chunk = [vec![b'x'; (1 << 20) - 1], vec![b'\n']].concat();
        for _ in 0..15 {
            state.take(&chunk, &mut pending);
        }
        state.finish();
        assert_eq!(std::fs::read(&path).unwrap(), chunk.repeat(15));
    }
}
