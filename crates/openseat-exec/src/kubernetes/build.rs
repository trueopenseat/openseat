//! Environments on the `kubernetes` kind (stage 6, piece 6.1-D3; §2, §5,
//! C29, C30, C31).
//!
//! An environment is built in place, in `envs/<key>.<claim>`, by build
//! pods: one pod for each command of the restore, as the `podman` kind
//! has one container for each. Nothing is ever built again or moved aside
//! under a name (S5 C97); the image is in the key, so a new platform is a
//! new key. Only the cache strategy `none` exists.
//!
//! 1.  Refused at once: a hold for replacing, a content type's own build
//!     steps (a build pod mounts no bundle), and on a cluster a name
//!     without a claim's number.
//! 2.  Under the key's lock: `taking_up` (S4 C129(2)); then what a build
//!     of the key that was cut off left is put right, from its note.
//! 3.  A finished environment is one the Hub has a record of
//!     (`<data dir>/kubernetes-envs/<name>.json`) whose tree is there:
//!     it is returned and no pod is made. A record without a tree is
//!     forgotten and the environment built.
//! 4.  The build takes a turn from the Hub's build slots, the gate of its
//!     space (shared; `remove_space` has it whole, and a build of a space
//!     that is being removed ends itself), room for one pod of its size
//!     on the backend (C37), and a user id of `build_uids` that no build
//!     holds and no pod runs as: the lowest whose claim
//!     ([`super::uids`]) is not there. A note (`building-<name>.json`)
//!     names the build, its id, its space and each pod before it is
//!     made.
//! 5.  The Hub makes the tree's directory (2770, the volume's group; C55)
//!     and, inside it, the build's scratch `.openseat-build` with the
//!     project: the lockfile and, for a `uv.lock`, the project file. A
//!     build pod mounts the tree read-write and its log's directory
//!     `logs/builds/<pod>`, and nothing else; it runs as the build's id
//!     with the network label `deny` and the agent's proxy port, which
//!     the Hub answers with its package proxy.
//! 6.  Each command's pod is made, and its end read from the cluster
//!     (C31), within what is left of `builds.timeout` on the Hub's clock.
//!     A pod is shown gone before the next is made. Its output is read
//!     from the log by opening it again for each look, no link followed,
//!     and written to the build's log, which is kept within its limit
//!     (`logs::BUILD_ENDS`) and passed on to the caller.
//! 7.  **Finishing** (C30), within `builds.timeout` and
//!     [`FINISH_ALLOWANCE`](super::tasks::FINISH_ALLOWANCE). The Hub asks
//!     the agent of the last pod, which has the tree mounted, to
//!     `finish`: the scratch is removed and stage 1's checks made. An
//!     agent that does not answer is replaced by a maintenance pod that
//!     does the same as the build's id, after the build's pod was ended
//!     and shown gone: no other pod mounts the tree. The Hub then reads
//!     the tree itself, no link followed, checks the same rules and
//!     limits, and compares what it counted with the agent's. The result
//!     is written to the row of the pod that finished before that pod or
//!     any directory is deleted, and a row that does not take it (it is
//!     closed, or another holder's) fails the build; then the launch
//!     scripts, the pod's end, and the record.
//!
//! A failure discards what the build made, in this order: its pods, each
//! deleted **and shown gone by a fresh look** (C18); its logs'
//! directories; the tree (by a maintenance pod where the Hub may not
//! remove it); its id, once no pod runs as it; the note. A step that
//! cannot be done ends the discarding there, and everything after it
//! stays named by the note: for the next call for the key, for
//! [`Ctx::heal_env`], and for the housekeeping, which acts on every note
//! whose key no call holds ([`Ctx::heal_notes`]) and gives back a claimed
//! id that no note names ([`Ctx::free_claims`]). A caller that went away
//! leaves the same.

use super::pod::{Mount, PodKind};
use super::tasks::{Ctx, Held, Maintained, Task, TaskEnd};
use crate::backend::{
    EnvKind, EnvironmentRef, EnvironmentSpec, Interpreter, LogSink, ReplaceCheck, io_error,
};
use crate::build_proxy::{BuildProxy, ProxyReport};
use crate::env::{self, BuildInputs, BuildSettings, lock_hosts, python_uv, r_renv};
use crate::podman::kind::build::write_whole;
use openseat_shim::{Limits, Summary};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::paths::{BUILD_RELAY_PORT, parse_tree_name};
use openseat_types::shared::files;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The Hub's directory of its records and notes of environments of this
/// kind, in its data directory: never mounted in a pod.
pub const RECORDS_DIR: &str = "kubernetes-envs";
/// The Hub's directory of the projects of builds under way.
pub const PROJECTS_DIR: &str = "kubernetes-builds";
/// The build's scratch in the tree it builds: its cache, home, temporary
/// directory and project. The finishing removes it.
pub const SCRATCH: &str = ".openseat-build";

/// The limits of an environment's tree: the walk's own ceilings. The size
/// of an environment is the volume's to bound.
pub const ENV_LIMITS: Limits = Limits {
    max_bytes: 256 << 30,
    max_entries: 8_000_000,
    max_depth: openseat_shim::DEPTH_CEILING,
};

/// What the Hub keeps of a finished environment of this kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub key: String,
    pub kind: EnvKind,
    pub interpreter: Interpreter,
    pub private_space_id: Option<SpaceId>,
    /// The image it was built in; `None` where pods are host processes.
    pub image: Option<String>,
    /// The space the build was for, and the user id it ran as: what a
    /// maintenance pod that removes the tree is made with.
    pub space: SpaceId,
    pub uid: u32,
    /// What the Hub counted in the finished tree.
    pub entries: u64,
    pub bytes: u64,
    /// Milliseconds since the Unix epoch, UTC.
    pub built_at: i64,
}

/// The note of a build under way, or of a removal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub key: String,
    pub build: String,
    pub uid: u32,
    pub space: SpaceId,
    /// The pods of the build, each written here before it is made.
    #[serde(default)]
    pub pods: Vec<InstanceId>,
    /// The word of the Hub process that wrote the note (that of its
    /// claims of build ids); none where ids are not claimed, or from a
    /// writer of an earlier release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// The member of that process (6.3-A): once it is gone, the note is
    /// of a call that ended, whatever its age.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    /// When the note was last written, in milliseconds since the Unix
    /// epoch on its writer's clock: at the start, before each pod and
    /// every [`NOTE_REFRESH`](super::tasks::NOTE_REFRESH) while the
    /// build waits. Only for reading: the age another process judges
    /// is the note file's time on the volume ([`Ctx::note_age`]), and
    /// any change of the note tells it that its writer lives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_at: Option<i64>,
}

/// What is added to the longest a build or a removal lasts before the
/// note of another Hub process is taken to be of a call that ended: a
/// note written late in its call, and the attributes a client of the
/// volume keeps for a while.
pub const OTHER_NOTE_SLACK: Duration = Duration::from_secs(120);

/// The file whose time is the volume's own clock now (6.3-A): written,
/// then read back, beside the notes.
const CLOCK: &str = "clock";

/// What healing a key's note came to.
enum Heal {
    /// Nothing is noted, or it was put right.
    Done,
    /// The note is of another Hub process's call that may still be going.
    Busy,
}

/// The note at `path`, read in a guarded thread or under the claims'
/// lock.
fn read_note_at(path: &Path) -> std::io::Result<Option<Note>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether `found` is the note `own` wrote: the same build by the same
/// process.
fn is_same_writer(found: Option<&Note>, own: &Note) -> bool {
    found.is_some_and(|found| found.build == own.build && found.process == own.process)
}

fn refused(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeRefused, message.into())
}

/// The name a build's room on the backend is kept under.
fn room_name(key: &str) -> String {
    format!("build {key}")
}

fn space_removed() -> Error {
    Error::new(
        ErrorCode::DeployCancelled,
        "the build was ended: the space it is for is being removed",
    )
}

/// A hold for replacing is refused: nothing is moved aside on this kind.
pub fn replacing_refused() -> Error {
    refused(
        "a `kubernetes` backend never moves an environment aside to build it again in its \
         place: the image is in the key, so a new platform is a new key",
    )
}

/// A content type's own build steps are refused: a build pod mounts the
/// environment and nothing of a bundle (§5).
pub fn steps_refused() -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        "this content type runs build steps of its own, and a `kubernetes` backend does not \
         run them in this release. Deploy this content on a backend of another kind",
    )
}

fn invalid_key(key: &str) -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        format!(
            "`{}` does not name an environment's tree",
            key.escape_debug()
        ),
    )
}

/// The outcome of a build's commands.
enum Outcome {
    /// Every command ended with 0; the last pod is kept for the finishing.
    Done,
    Failed {
        step: usize,
        code: Option<i32>,
    },
    TimedOut,
}

/// A task that ends when its owner is dropped.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn spawn(work: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(Some(tokio::spawn(work)))
    }

    async fn stop(mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

async fn read_json<T: serde::de::DeserializeOwned + Send + 'static>(
    path: PathBuf,
) -> std::io::Result<Option<T>> {
    files::call(move || match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    })
    .await
}

async fn forget(path: PathBuf) -> std::io::Result<()> {
    files::call(move || match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    })
    .await
}

impl Ctx<'_> {
    fn records_dir(&self) -> PathBuf {
        self.layout.data_dir().join(RECORDS_DIR)
    }

    fn record_path(&self, key: &str) -> PathBuf {
        self.records_dir().join(format!("{key}.json"))
    }

    fn note_path(&self, key: &str) -> PathBuf {
        self.records_dir().join(format!("building-{key}.json"))
    }

    fn staging(&self, build: &str) -> PathBuf {
        self.layout.data_dir().join(PROJECTS_DIR).join(build)
    }

    fn kept(&self, what: &str, e: &std::io::Error) -> Error {
        self.volume_error(&format!("the Hub's {what} of an environment"), e)
    }

    /// The Hub's record of a finished environment, if it has one.
    pub async fn env_record(&self, key: &str) -> Result<Option<Record>> {
        read_json(self.record_path(key))
            .await
            .map_err(|e| self.kept("record", &e))
    }

    async fn note(&self, key: &str) -> Result<Option<Note>> {
        read_json(self.note_path(key))
            .await
            .map_err(|e| self.kept("note", &e))
    }

    /// The note with this process's word, its member and the time.
    fn stamp(&self, note: &mut Note) {
        if self.claims_ids() {
            note.process = Some(self.claims().process().to_owned());
            note.member = Some(self.remote.config().member_id.clone());
        } else {
            note.process = None;
            note.member = None;
        }
        note.written_at = Some(env::now_millis());
    }

    /// The error of a build or removal whose note another Hub process
    /// took over to put it right: it makes nothing more, and records
    /// nothing.
    fn note_lost(key: &str) -> Error {
        crate::error::busy(
            "builds",
            format!(
                "the note of the environment {key} is no longer this Hub process's: another \
                 Hub process took the build or removal for one that was cut off, and puts it \
                 right; try again later"
            ),
        )
    }

    /// Writes a note with this process's word and the time of writing.
    /// `first`: the note is made, and no note may be there; otherwise
    /// the note there must still be this one's, as this process wrote
    /// it. Both are looked at under the claims' lock, which a take-over
    /// ([`Ctx::take_over`]) holds too: a note another process took over
    /// is never written again by its former writer.
    async fn write_note(&self, note: &mut Note, first: bool) -> Result<()> {
        self.stamp(note);
        if !self.claims_ids() {
            return self
                .write_kept(self.note_path(&note.key), &*note, "note")
                .await;
        }
        let bytes = serde_json::to_vec(&*note).map_err(|e| refused(e.to_string()))?;
        let (dir, path, own) = (self.records_dir(), self.note_path(&note.key), note.clone());
        let written = self
            .claims()
            .under_lock(move || {
                let found = read_note_at(&path)?;
                let ours = if first {
                    found.is_none()
                } else {
                    is_same_writer(found.as_ref(), &own)
                };
                if !ours {
                    return Ok(false);
                }
                std::fs::create_dir_all(&dir)?;
                write_whole(&path, &bytes)?;
                Ok(true)
            })
            .await
            .map_err(|e| self.kept("note", &e))?;
        if written {
            Ok(())
        } else if first {
            Err(crate::error::busy(
                "builds",
                format!(
                    "the environment {} is being built or removed by another Hub process; \
                     try again later",
                    note.key
                ),
            ))
        } else {
            Err(Self::note_lost(&note.key))
        }
    }

    /// Writes the note of a build under way again, unchanged but for its
    /// time: its lease (6.3-A). `false` when it is no longer this
    /// build's.
    async fn renew_note(&self, note: &Note) -> Result<bool> {
        if !self.claims_ids() {
            return Ok(true);
        }
        let (dir, path, own) = (self.records_dir(), self.note_path(&note.key), note.clone());
        self.claims()
            .under_lock(move || {
                let Some(mut found) = read_note_at(&path)? else {
                    return Ok(false);
                };
                if !is_same_writer(Some(&found), &own) {
                    return Ok(false);
                }
                found.written_at = Some(env::now_millis());
                let bytes = serde_json::to_vec(&found)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                std::fs::create_dir_all(&dir)?;
                write_whole(&path, &bytes)?;
                Ok(true)
            })
            .await
            .map_err(|e| self.kept("note", &e))
    }

    /// Runs `f` while the note is still the one `note` names: under the
    /// claims' lock, which a take-over ([`Ctx::take_over`]) holds too, so
    /// nothing `f` writes follows a take-over (6.3-A). `None` when the
    /// note is no longer this one's and `f` did not run.
    async fn while_noted_raw<T, F>(&self, note: &Note, f: F) -> std::io::Result<Option<T>>
    where
        T: Send + 'static,
        F: Fn() -> std::io::Result<T> + Clone + Send + 'static,
    {
        if !self.claims_ids() {
            return files::call(move || f().map(Some)).await;
        }
        let (path, own) = (self.note_path(&note.key), note.clone());
        self.claims()
            .under_lock(move || {
                if !is_same_writer(read_note_at(&path)?.as_ref(), &own) {
                    return Ok(None);
                }
                f().map(Some)
            })
            .await
    }

    /// [`Ctx::while_noted_raw`] for a write into the tree of the build: a
    /// note another process took over is [`Ctx::note_lost`], and a tree
    /// another process removed, or another build made again, is never
    /// written into by this one.
    async fn while_noted<T, F>(&self, note: &Note, what: &str, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: Fn() -> std::io::Result<T> + Clone + Send + 'static,
    {
        match self.while_noted_raw(note, f).await {
            Ok(Some(done)) => Ok(done),
            Ok(None) => Err(Self::note_lost(&note.key)),
            Err(e) => Err(self.volume_error(what, &e)),
        }
    }

    /// Writes the record of a finished build, under the claims' lock and
    /// only while its note is still this build's: a writer that stood
    /// still while another process put its build right (its tree removed,
    /// its id given back) records nothing (6.3-A). While another process
    /// holds the lock, it is tried again until `until` (the end of the
    /// build's own time): a finished build is not discarded for a lock
    /// that was busy for a while. The caller keeps the note's lease.
    async fn write_record(
        &self,
        note: &Note,
        record: &Record,
        until: tokio::time::Instant,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(record).map_err(|e| refused(e.to_string()))?;
        let (dir, record_path) = (self.records_dir(), self.record_path(&note.key));
        loop {
            let (dir, record_path, bytes) = (dir.clone(), record_path.clone(), bytes.clone());
            let written = self
                .while_noted_raw(note, move || {
                    std::fs::create_dir_all(&dir)?;
                    write_whole(&record_path, &bytes)
                })
                .await;
            match written {
                Ok(Some(())) => return Ok(()),
                Ok(None) => return Err(Self::note_lost(&note.key)),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && tokio::time::Instant::now() < until =>
                {
                    tracing::info!(
                        environment = %note.key,
                        "the claims' lock is another Hub process's: the record is written \
                         when it is free"
                    );
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => return Err(self.kept("record", &e)),
            }
        }
    }

    /// Removes the note, under the claims' lock and only while it is
    /// still the one `note` names: never one another process took over.
    async fn forget_note(&self, note: &Note) -> Result<()> {
        if !self.claims_ids() {
            return forget(self.note_path(&note.key))
                .await
                .map_err(|e| self.kept("note", &e));
        }
        let (path, own) = (self.note_path(&note.key), note.clone());
        self.claims()
            .under_lock(move || {
                if !is_same_writer(read_note_at(&path)?.as_ref(), &own) {
                    return Ok(());
                }
                match std::fs::remove_file(&path) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            })
            .await
            .map_err(|e| self.kept("note", &e))
    }

    /// Whether the note there is still the one `note` names.
    async fn still_noted(&self, note: &Note) -> Result<bool> {
        if !self.claims_ids() {
            return Ok(true);
        }
        let found = self.note(&note.key).await?;
        Ok(is_same_writer(found.as_ref(), note))
    }

    /// Takes the note of a call that is not this process's for this
    /// process, to put it right: under the claims' lock, only while it
    /// is still exactly as it was judged (a note its writer renewed or
    /// changed since stays its writer's), and only while this process's
    /// member holds. Answers the note as this process wrote it, and
    /// whether the record is there; `None` when it is not taken. A note
    /// of this process is answered as it is.
    async fn take_over(&self, judged: &Note) -> Result<Option<(Note, bool)>> {
        if !self.claims_ids() || judged.process.as_deref() == Some(self.claims().process()) {
            let finished = self.env_record(&judged.key).await?.is_some();
            return Ok(Some((judged.clone(), finished)));
        }
        if !self.claims().is_current() {
            return Ok(None);
        }
        let mut taken = judged.clone();
        self.stamp(&mut taken);
        let bytes = serde_json::to_vec(&taken).map_err(|e| refused(e.to_string()))?;
        let (dir, path, record_path, judged) = (
            self.records_dir(),
            self.note_path(&judged.key),
            self.record_path(&judged.key),
            judged.clone(),
        );
        let current = self.claims().currency();
        let finished = self
            .claims()
            .under_lock(move || {
                // The member may have stopped holding while the lock was
                // waited for (piece 6.1-G).
                if !current() || read_note_at(&path)?.as_ref() != Some(&judged) {
                    return Ok(None);
                }
                std::fs::create_dir_all(&dir)?;
                write_whole(&path, &bytes)?;
                Ok(Some(std::fs::symlink_metadata(&record_path).is_ok()))
            })
            .await
            .map_err(|e| self.kept("note", &e))?;
        Ok(finished.map(|finished| (taken, finished)))
    }

    /// How old the note of `key` is by the volume's clock: the time of
    /// a file written now beside it, less the time of the note's last
    /// write. Both are the server's on NFS, so the clocks of the Hub
    /// processes never meet. `None` without a note.
    async fn note_age(&self, key: &str) -> Result<Option<Duration>> {
        let (dir, path) = (self.records_dir(), self.note_path(key));
        files::call(move || {
            use std::io::Write;
            let written = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta.modified()?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            let mut clock = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(dir.join(CLOCK))?;
            clock.write_all(b"now\n")?;
            clock.sync_all()?;
            let now = clock.metadata()?.modified()?;
            Ok(Some(now.duration_since(written).unwrap_or_default()))
        })
        .await
        .map_err(|e| self.kept("note", &e))
    }

    /// The longest a build or a removal of another Hub process lasts
    /// after the last write of its note: the build's time, its
    /// finishing, a maintenance pod and its going, and
    /// [`OTHER_NOTE_SLACK`].
    fn other_note_life(&self) -> Duration {
        let waits = self.work.waits();
        waits.other_note_life.unwrap_or(
            self.work.builds.timeout
                + waits.finish_allowance
                + waits.maintenance
                + waits.gone
                + OTHER_NOTE_SLACK,
        )
    }

    /// Whether a note is of a call of another Hub process that may still
    /// be going (6.3-A): replicas share the notes, and each knows only its
    /// own calls. A note of an earlier writer, or of where ids are not
    /// claimed, is not; nor one whose member is gone (a restarted Hub's
    /// earlier process), whatever its age. Of a live member, it is while
    /// it is younger than [`Ctx::other_note_life`] by the volume's clock;
    /// its writer renews it while it waits.
    async fn of_another_live_call(&self, note: &Note) -> Result<bool> {
        let Some(process) = &note.process else {
            return Ok(false);
        };
        if !self.claims_ids() || process == self.claims().process() {
            return Ok(false);
        }
        if let Some(member) = &note.member
            && *member != self.remote.config().member_id
            && self.remote.holders().is_gone(member).await
        {
            return Ok(false);
        }
        Ok(match self.note_age(&note.key).await? {
            Some(age) => age < self.other_note_life(),
            // Gone meanwhile: the take-over finds it changed.
            None => true,
        })
    }

    async fn write_kept<T: Serialize>(&self, path: PathBuf, value: &T, what: &str) -> Result<()> {
        let bytes = serde_json::to_vec(value).map_err(|e| refused(e.to_string()))?;
        let dir = self.records_dir();
        files::call(move || {
            std::fs::create_dir_all(&dir)?;
            write_whole(&path, &bytes)
        })
        .await
        .map_err(|e| self.kept(what, &e))
    }

    /// The mount of an environment's tree in the pod that builds it, or
    /// in a maintenance pod. A tree under a bare key has no such mount on
    /// a cluster.
    fn tree_mount(&self, tree: &str, path: &Path) -> Result<Mount> {
        match parse_tree_name(tree) {
            Some((key, Some(claim))) => Ok(Mount::environment_build(key, &claim.to_string(), path)),
            // Where pods are host processes nothing is mounted.
            Some((key, None)) if self.on.is_none() => Ok(Mount::environment(key, path)),
            Some(_) => Err(refused(
                "an environment under a name without a claim's number is not built or \
                 emptied by a pod on a `kubernetes` backend",
            )),
            None => Err(invalid_key(tree)),
        }
    }

    /// A user id of `build_uids` that no build holds and no pod runs as
    /// (C18): the lowest without a claim. Where pods are host processes
    /// and no test gave a range, the Hub's. What is answered beside it
    /// is held until the note that names the id is written.
    async fn take_uid(&self, key: &str) -> Result<(u32, Option<super::uids::Taken<'_>>)> {
        if !self.claims_ids() {
            return Ok((rustix::process::getuid().as_raw(), None));
        }
        // A member that no longer holds starts no build (piece 6.1-G):
        // the refusal a Hub gives while its heartbeat is late.
        if !self.claims().is_current() {
            return Err(openseat_types::error::Error::new(
                openseat_types::error::ErrorCode::StorageDatabaseUnavailable,
                super::uids::FENCED,
            ));
        }
        // The ids of pods the cluster has, whoever made them, and of the
        // open rows. A list that is not complete adds nothing; the
        // claims hold what builds hold.
        let cfg = self.remote.config();
        let mut elsewhere = std::collections::BTreeSet::new();
        if let Ok(listed) = self
            .remote
            .cluster()
            .list(&cfg.installation, &cfg.backend)
            .await
        {
            elsewhere.extend(listed.pods.iter().map(|pod| pod.shape.uid));
        }
        for row in self.remote.records().list(Some(&cfg.backend), true).await? {
            elsewhere.extend(u32::try_from(row.uid).ok());
        }
        match self
            .claims()
            .take(key, &elsewhere)
            .await
            .map_err(|e| self.kept("claim of a build's user id", &e))?
        {
            Some(taken) => Ok((taken.uid(), Some(taken))),
            None => Err(crate::error::busy(
                "builds",
                "every user id of `build_uids` is held by a build, or by a pod that is not \
                 shown gone; raise the range or wait",
            )),
        }
    }

    /// Gives a build's user id back, when its claim names `key`: only
    /// once a fresh look shows no pod running as it (C18).
    async fn give_uid(&self, uid: u32, key: &str) -> Result<()> {
        if !self.claims_ids() || !self.claims().contains(uid) {
            return Ok(());
        }
        if !self.uid_unused(uid).await? {
            return Err(crate::error::busy(
                "a build's user id",
                format!(
                    "the user id {uid} of a build is not given back: a pod that runs as it \
                     is not shown gone"
                ),
            ));
        }
        self.claims()
            .give(uid, key)
            .await
            .map(|_| ())
            .map_err(|e| self.kept("claim of a build's user id", &e))
    }

    /// The image a build's pods run, the id every one of them must
    /// report (C58), and the settings with the image's own tools. Where
    /// pods are host processes there is no image.
    ///
    /// A spec names its image by the id the Hub recorded, or by a
    /// configured image's name or reference. The image is the one its
    /// check pod examined (piece 6.1-D2): the pod names it by the
    /// operator's reference, which is by digest, and an image that was
    /// not examined, is not usable or is built for another platform is
    /// refused with the examination's own reason.
    fn build_image(
        &self,
        spec: &EnvironmentSpec,
    ) -> Result<(String, Option<String>, BuildSettings)> {
        let mut settings = self.work.builds.clone();
        let Some(on) = self.on else {
            return Ok((String::new(), None, settings));
        };
        let missing = |why: String| Error::new(ErrorCode::BackendImageMissing, why);
        let Some(named) = spec.image.as_deref().filter(|i| !i.is_empty()) else {
            return Err(missing(
                "the environment names no image, and a build's pod runs in one".to_owned(),
            ));
        };
        let (image, image_id) = match self.examiner {
            Some(examiner) => {
                let (image, id) = examiner
                    .images
                    .usable(named)
                    .map_err(|(code, why)| Error::new(code, why))?;
                (image, Some(id))
            }
            None => (
                on.images
                    .iter()
                    .find(|i| i.name == named || i.reference == named)
                    .cloned()
                    .ok_or_else(|| {
                        missing(format!("`{named}` is none of the configured images"))
                    })?,
                None,
            ),
        };
        if spec.kind != EnvKind::RRenv {
            settings.uv = image
                .tools
                .get("uv")
                .map(|dir| dir.join("uv"))
                .ok_or_else(|| {
                    Error::new(
                        ErrorCode::BackendImageUnusable,
                        format!(
                            "the image `{}` has no tool `uv`, which builds its Python \
                             environments",
                            image.name
                        ),
                    )
                })?;
        }
        if let Some(r_platform) = &image.r_platform {
            settings.r_platform.clone_from(r_platform);
        }
        Ok((image.reference.clone(), image_id, settings))
    }

    /// `prepare`: the finished environment of `spec`, built by build pods
    /// when the Hub has no record of it.
    pub async fn prepare_env(
        &self,
        spec: EnvironmentSpec,
        sink: LogSink,
    ) -> Result<EnvironmentRef> {
        if spec.before_replacing.is_some() {
            return Err(replacing_refused());
        }
        if !spec.steps.is_empty() {
            return Err(steps_refused());
        }
        let env_dir = self.layout.environment(&spec.key);
        let mount = self.tree_mount(&spec.key, &env_dir)?;
        let turn = self.work.key_lock(&spec.key);
        let _turn = turn.lock().await;
        if let Some(taking_up) = &spec.taking_up {
            taking_up.run().await?;
        }
        self.heal_locked(&spec.key).await?;
        let volume = self.volume()?;
        if self.env_record(&spec.key).await?.is_some() {
            let there = volume
                .is_there(&env_dir)
                .await
                .map_err(|e| self.volume_error("an environment's tree cannot be looked at", &e))?;
            if there {
                return Ok(EnvironmentRef {
                    key: spec.key.clone(),
                    path: env_dir,
                    reused: true,
                });
            }
            // A record of a tree that is gone: forgotten, and built.
            forget(self.record_path(&spec.key))
                .await
                .map_err(|e| self.kept("record", &e))?;
        }
        let _slot = self
            .work
            .slots
            .take_owned()
            .await
            .map_err(|_| refused("the build slots are closed"))?;
        // The space's gate, shared: `remove_space` waits for this build,
        // and tells it to end.
        let space = self.work.space(spec.space_id);
        if space.is_being_removed() {
            return Err(space_removed());
        }
        let _shared = space.gate.clone().read_owned().await;
        // C37: a build is one pod of its size at a time.
        let backend = self.remote.config().backend.clone();
        let room = room_name(&spec.key);
        if !self
            .work
            .reserve(&backend, &room, None, self.work.build_sizes.0)
        {
            return Err(super::tasks::at_capacity("a build's pod"));
        }
        let (uid, taken) = match self.take_uid(&spec.key).await {
            Ok(taken) => taken,
            Err(e) => {
                self.work.release(&room);
                return Err(e);
            }
        };
        #[cfg(feature = "host-pod")]
        if self.work.crashes_at(super::tasks::Crash::AfterUidClaimed) {
            // As a Hub that stopped here: its memory is gone, and what
            // it wrote stays.
            self.work.release(&room);
            return Err(refused("stopped by the test after the claim"));
        }
        let mut note = Note {
            key: spec.key.clone(),
            build: spec.build_id.to_string(),
            uid,
            space: spec.space_id,
            pods: Vec::new(),
            process: None,
            member: None,
            written_at: None,
        };
        if let Err(e) = self.write_note(&mut note, true).await {
            // No pod ran as the id: given back at once; nothing else of
            // this build was made, and the note there is not its own.
            if self.claims_ids() {
                let _ = self.claims().give(uid, &spec.key).await;
            }
            drop(taken);
            self.work.release(&room);
            return Err(e);
        }
        // The note names the id now.
        drop(taken);
        // The end of the build's own time, its finishing included.
        let until = tokio::time::Instant::now()
            + self.work.builds.timeout
            + self.work.waits().finish_allowance;
        let built = async {
            let lease = note.clone();
            let (image, summary) = self
                .leased(&lease, self.build(&spec, &mut note, &mount, &sink))
                .await?;
            #[cfg(feature = "host-pod")]
            self.work
                .paused_at(super::tasks::PausePoint::BeforeRecord)
                .await;
            let record = Record {
                key: spec.key.clone(),
                kind: spec.kind,
                interpreter: spec.interpreter.clone(),
                private_space_id: spec.private_space_id,
                image: (!image.is_empty()).then_some(image),
                space: spec.space_id,
                uid,
                entries: summary.entries,
                bytes: summary.bytes,
                built_at: env::now_millis(),
            };
            self.leased(&note, self.write_record(&note, &record, until))
                .await
        };
        let built = tokio::select! {
            built = built => built,
            () = async {
                while !space.is_being_removed() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            } => Err(space_removed()),
        };
        match built {
            Ok(()) => {
                // The build's own leftovers; the tree stays.
                if let Err(e) = self.discard_in_space(&note, true).await {
                    tracing::warn!(
                        build = %note.build,
                        error = %e,
                        "a finished build's leftovers could not be removed; the note names them"
                    );
                }
                Ok(EnvironmentRef {
                    key: spec.key.clone(),
                    path: env_dir,
                    reused: false,
                })
            }
            Err(error) => {
                if let Err(e) = self.discard_in_space(&note, false).await {
                    tracing::warn!(
                        build = %note.build,
                        error = %e,
                        "what a failed build made could not be removed; the note names it"
                    );
                }
                Err(error)
            }
        }
    }

    /// [`Ctx::discard_in_space`] with the gate of the note's space taken,
    /// shared, for a caller that does not hold it.
    async fn discard(&self, note: &Note, keep_tree: bool) -> Result<()> {
        let space = self.work.space(note.space);
        let _shared = space.gate.clone().read_owned().await;
        self.discard_in_space(note, keep_tree).await
    }

    /// Removes what a build made, from its note, in this order: its pods,
    /// each deleted and shown gone by a fresh look (C18); its logs'
    /// directories and its project; the tree unless `keep_tree`, once no
    /// pod runs as the build's id; its id; the note. An error ends it
    /// there and leaves the note: while a pod may still be there, the
    /// tree it mounts stays and its id is nobody else's. The build's
    /// room on the backend is given back once its pods are shown gone,
    /// whatever of the rest is done. The caller holds the gate of the
    /// note's space.
    async fn discard_in_space(&self, note: &Note, keep_tree: bool) -> Result<()> {
        // A note another process took over is its own to put right, and
        // one that is gone was put right (6.3-A).
        if !self.still_noted(note).await? {
            self.work.release(&room_name(&note.key));
            tracing::info!(
                environment = %note.key,
                build = %note.build,
                "what the build made is put right by another Hub process: its note is no longer \
                 this process's"
            );
            return Ok(());
        }
        let volume = self.volume()?;
        for pod in &note.pods {
            self.end(pod).await?;
            let log_dir = self.layout.build_logs().join(pod.as_str());
            match volume.remove_tree(&log_dir).await {
                Ok(super::files::Removal::Gone) => {}
                Ok(super::files::Removal::Denied(why)) => {
                    return Err(refused(super::kind::without_volume_paths(
                        &format!("a build's log directory cannot be removed: {why}"),
                        self.layout.data_dir(),
                    )));
                }
                Err(e) => {
                    return Err(self.volume_error("a build's log directory cannot be removed", &e));
                }
            }
        }
        // The build's pods are shown gone: its room is given back, also
        // when what follows cannot be done yet. A maintenance pod of it
        // that is still there counts by itself.
        let room = room_name(&note.key);
        let rest = self.discard_rest(note, keep_tree, &room).await;
        self.work.release(&room);
        rest
    }

    /// [`Ctx::discard_in_space`] after the build's pods.
    async fn discard_rest(&self, note: &Note, keep_tree: bool, room: &str) -> Result<()> {
        let staging = self.staging(&note.build);
        files::call(move || match std::fs::remove_dir_all(&staging) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        })
        .await
        .map_err(|e| self.kept("project of a build", &e))?;
        if !keep_tree {
            // C18: a pod of the build that the note does not name (the
            // maintenance pod of its finishing) may still write into
            // the tree: it runs as the build's id.
            if self.claims_ids()
                && self.claims().contains(note.uid)
                && !self.uid_unused(note.uid).await?
            {
                return Err(crate::error::busy(
                    "a build's tree",
                    format!(
                        "the tree of a build is not removed: a pod that runs as its user id \
                         {} is not shown gone",
                        note.uid
                    ),
                ));
            }
            let env_dir = self.layout.environment(&note.key);
            let mount = self.tree_mount(&note.key, &env_dir)?;
            let covered = self.work.holds_room(room);
            self.remove_dir(note.space, &env_dir, &mount, Some(note.uid), covered)
                .await?;
        }
        self.give_uid(note.uid, &note.key).await?;
        self.forget_note(note).await
    }

    async fn heal_locked(&self, key: &str) -> Result<()> {
        match self.heal_noted(key).await? {
            Heal::Done => Ok(()),
            Heal::Busy => Err(crate::error::busy(
                "builds",
                format!(
                    "the environment {key} is being built or removed by another Hub process; \
                     try again later"
                ),
            )),
        }
    }

    /// What a build or removal of `key` that was cut off left is put
    /// right, from its note; the caller holds the key.
    ///
    /// A note of another Hub process's call that may still be going
    /// ([`Ctx::of_another_live_call`]) is that process's to finish or to
    /// put right: it is left alone, and with the record already there
    /// the build ended and only its own leftovers wait for it, so the
    /// environment is there (`Done`); without the record it is `Busy`.
    /// Any other note is first taken over for this process
    /// ([`Ctx::take_over`]), so that its former writer, should it still
    /// run, makes nothing more and records nothing.
    async fn heal_noted(&self, key: &str) -> Result<Heal> {
        let Some(note) = self.note(key).await? else {
            return Ok(Heal::Done);
        };
        if self.of_another_live_call(&note).await? {
            return Ok(if self.env_record(key).await?.is_some() {
                Heal::Done
            } else {
                Heal::Busy
            });
        }
        // A record beside the note: the build ended, and only its
        // leftovers were not removed.
        let Some((note, finished)) = self.take_over(&note).await? else {
            return Ok(Heal::Busy);
        };
        self.discard(&note, finished).await?;
        if let Ok(build) = note.build.parse() {
            crate::logs::keep_last_of(crate::logs::build_log(self.layout, build)).await;
        }
        Ok(Heal::Done)
    }

    /// The housekeeping's look at the notes: what a build or a removal
    /// that was cut off left is put right, for every note whose key no
    /// call of this process holds. What cannot be put right now (a pod
    /// that is not shown gone) stays noted and is logged.
    pub(super) async fn heal_notes(&self) {
        // A former Hub beside its successor puts nothing right: the note
        // may be of the successor's build, and healing gives its id back
        // (piece 6.1-G).
        if self.claims_ids() && !self.claims().is_current() {
            tracing::debug!(
                "the notes of builds are not healed: {}",
                super::uids::FENCED
            );
            return;
        }
        let dir = self.records_dir();
        let listed = files::call(move || {
            let list = match std::fs::read_dir(&dir) {
                Ok(list) => list,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(e),
            };
            let mut keys = Vec::new();
            for entry in list {
                let name = entry?.file_name();
                if let Some(key) = name
                    .to_str()
                    .and_then(|n| n.strip_prefix("building-"))
                    .and_then(|n| n.strip_suffix(".json"))
                {
                    keys.push(key.to_owned());
                }
            }
            Ok(keys)
        })
        .await;
        let keys = match listed {
            Ok(keys) => keys,
            Err(e) => {
                tracing::warn!("the notes of builds could not be listed: {e}");
                return;
            }
        };
        for key in keys {
            if parse_tree_name(&key).is_none() {
                continue;
            }
            let turn = self.work.key_lock(&key);
            let Ok(_turn) = turn.try_lock() else { continue };
            match self.heal_noted(&key).await {
                Ok(Heal::Done) => {}
                Ok(Heal::Busy) => tracing::debug!(
                    environment = %key,
                    "the note is of another Hub process's call that may still be going"
                ),
                Err(e) => tracing::warn!(
                    environment = %key,
                    error = %e,
                    "what a build left could not be removed yet; its note stays"
                ),
            }
        }
    }

    /// The housekeeping's look at the claims of build ids: one that no
    /// note names, that is not being taken now, and that is older than a
    /// claim whose note is still being written, is what a Hub that
    /// stopped between the two left. It is given back once a fresh look
    /// shows no pod running as it (C18).
    ///
    /// The claim of a **check** (a probe pod of the protections, or an
    /// image's check pod; piece 6.1-D2) has no note. Its check exists
    /// while this process runs it (the id is being taken), while a pod
    /// of the backend runs as the id, a check pod that is being deleted
    /// included, and, for a check of another Hub process, which may be
    /// between two of its pods, until the claim is as old as a check
    /// pod may become. A claim whose check no longer exists is given
    /// back: one of a probe that was given up part way keeps its id
    /// until its pod is shown gone, and no longer.
    ///
    /// **A former Hub beside its successor** (piece 6.1-G) frees nothing:
    /// while its member no longer holds, this returns at once, and
    /// [`UidClaims::give`](super::uids::UidClaims::give) refuses as well.
    ///
    /// **Between two live Hub processes** (several replicas, 6.3-A,
    /// C71 (2)): a give is made under the claims' lock that every
    /// process takes; a check or an emptying of another process is left
    /// alone until it is as old as a check pod may become, which its
    /// process prevents while it lives by keeping it fresh, and is given
    /// back only while it is still that old. What stays open is written
    /// at [`UidClaims::give`](super::uids::UidClaims::give).
    pub(super) async fn free_claims(&self) {
        if !self.claims_ids() {
            return;
        }
        if !self.claims().is_current() {
            tracing::debug!("no claim of a build's id is freed: {}", super::uids::FENCED);
            return;
        }
        // The lock every process takes to give back (6.3-A, C71 (2)).
        if let Err(e) = self.claims().make_lock().await {
            tracing::warn!("the lock of the claims of builds' user ids could not be made: {e}");
            return;
        }
        let claims = match self.claims().claims().await {
            Ok(claims) => claims,
            Err(e) => {
                tracing::warn!("the claims of builds' user ids could not be listed: {e}");
                return;
            }
        };
        let settle = self.work.waits().claim_settle;
        for claim in claims {
            if claim.age < settle || self.claims().is_being_taken(claim.uid) {
                continue;
            }
            // A build holds its key from before its claim to its end.
            let named = parse_tree_name(&claim.holder).is_some();
            let turn = named.then(|| self.work.key_lock(&claim.holder));
            let _turn = match &turn {
                Some(turn) => match turn.try_lock() {
                    Ok(held) => Some(held),
                    Err(_) => continue,
                },
                None => None,
            };
            if named {
                match self.note(&claim.holder).await {
                    Ok(Some(note)) if note.uid == claim.uid => continue,
                    Ok(_) => {}
                    Err(_) => continue,
                }
            }
            if self.claims().is_being_taken(claim.uid) {
                continue;
            }
            // A check or an emptying of another process stands until it
            // is as old as a check pod may become; its process keeps it
            // fresh while it lives, and the give holds only while it is
            // still that old (6.3-A, C71 (2)).
            let life = if super::uids::is_process_claim(&claim.holder)
                && !self.claims().is_own(&claim.holder)
            {
                self.work.waits().check_life
            } else {
                Duration::ZERO
            };
            if claim.age < life {
                continue;
            }
            match self.uid_unused(claim.uid).await {
                Ok(true) => match self
                    .claims()
                    .give_older(claim.uid, &claim.holder, life)
                    .await
                {
                    Ok(false) => tracing::debug!(
                        uid = claim.uid,
                        holder = %claim.holder,
                        "a claim of a user id stays: it changed since it was listed"
                    ),
                    Ok(true) => tracing::info!(
                        uid = claim.uid,
                        holder = %claim.holder,
                        "a claim of a user id of `build_uids` whose holder is gone was given back"
                    ),
                    Err(e) => tracing::warn!(uid = claim.uid, "a claim was not removed: {e}"),
                },
                Ok(false) => tracing::info!(
                    uid = claim.uid,
                    holder = %claim.holder,
                    "a user id of `build_uids` stays held: a pod runs as it"
                ),
                Err(e) => tracing::warn!(uid = claim.uid, error = %e, "a claim was not looked at"),
            }
        }
    }

    /// `heal`: puts right what a build of `key` that was cut off left.
    pub async fn heal_env(&self, key: &str) -> Result<()> {
        if parse_tree_name(key).is_none() {
            return Err(invalid_key(key));
        }
        let turn = self.work.key_lock(key);
        let _turn = turn.lock().await;
        self.heal_locked(key).await
    }

    /// `remove`: an environment's files and the Hub's record of it. The
    /// record goes first, so that nothing partly removed is believed
    /// finished; a note takes its place until the tree is gone.
    pub async fn remove_env(&self, key: &str, still_unused: Option<ReplaceCheck>) -> Result<()> {
        if parse_tree_name(key).is_none() {
            return Err(invalid_key(key));
        }
        let turn = self.work.key_lock(key);
        let _turn = turn.lock().await;
        if let Some(check) = still_unused {
            check.run().await?;
        }
        self.heal_locked(key).await?;
        let env_dir = self.layout.environment(key);
        let volume = self.volume()?;
        let Some(record) = self.env_record(key).await? else {
            // No record and no note: a tree that is there all the same is
            // no build's of this Hub's knowing, and the Hub removes it
            // itself or says that it cannot.
            return match volume.remove_tree(&env_dir).await {
                Ok(super::files::Removal::Gone) => Ok(()),
                Ok(super::files::Removal::Denied(why)) => {
                    Err(refused(super::kind::without_volume_paths(
                        &format!("the environment's tree cannot be removed: {why}"),
                        self.layout.data_dir(),
                    )))
                }
                Err(e) => Err(self.volume_error("the environment's tree cannot be removed", &e)),
            };
        };
        let space = self.work.space(record.space);
        let _shared = space.gate.clone().read_owned().await;
        // The id the build ran as was given back long ago and may be
        // another build's now: a pod that empties the tree runs as an id
        // taken for this removal. A finished tree's directories are the
        // group's to write (the finishing made them so), so any id of
        // the volume's group removes it, as the Hub itself does; a
        // directory whose rights were taken away since is emptied as its
        // owner only if that id can be claimed ([`Ctx::remove_dir`]).
        let (uid, taken) = self.take_uid(key).await?;
        let mut note = Note {
            key: key.to_owned(),
            build: format!("removal-{}", InstanceId::new()),
            uid,
            space: record.space,
            pods: Vec::new(),
            process: None,
            member: None,
            written_at: None,
        };
        if let Err(e) = self.write_note(&mut note, true).await {
            if self.claims_ids() {
                let _ = self.claims().give(uid, key).await;
            }
            return Err(e);
        }
        drop(taken);
        forget(self.record_path(key))
            .await
            .map_err(|e| self.kept("record", &e))?;
        self.discard_in_space(&note, false).await
    }

    /// Whether the Hub has a record of the environment. The platform is
    /// the image, which is in the key, so a finished environment was never
    /// built for another.
    ///
    /// The record is on the volume: it is looked for in a guarded
    /// thread, within the limit of one call (C29), though the caller is
    /// no task. A volume that does not answer shows no record.
    pub fn env_finished(&self, key: &str) -> bool {
        if parse_tree_name(key).is_none() {
            return false;
        }
        let path = self.record_path(key);
        files::call_blocking(move || {
            Ok(std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()))
        })
        .unwrap_or(false)
    }

    /// `work`, with the note written again every
    /// [`NOTE_REFRESH`](super::tasks::NOTE_REFRESH) while it goes: its
    /// lease, which another Hub process reads (6.3-A). A note that is no
    /// longer this build's ends it.
    async fn leased<T>(&self, note: &Note, work: impl Future<Output = Result<T>>) -> Result<T> {
        let every = self.work.waits().note_refresh;
        let lease = note.clone();
        let renewing = async {
            loop {
                tokio::time::sleep(every).await;
                match self.renew_note(&lease).await {
                    Ok(true) => {}
                    Ok(false) => return Self::note_lost(&lease.key),
                    Err(e) => tracing::warn!(
                        environment = %lease.key,
                        error = %e,
                        "the note of a build under way was not written again"
                    ),
                }
            }
        };
        tokio::select! {
            done = work => done,
            lost = renewing => Err(lost),
        }
    }

    /// The build's commands and its finishing. Returns the image and what
    /// the Hub counted in the finished tree.
    async fn build(
        &self,
        spec: &EnvironmentSpec,
        note: &mut Note,
        mount: &Mount,
        sink: &LogSink,
    ) -> Result<(String, Summary)> {
        let deadline = tokio::time::Instant::now() + self.work.builds.timeout;
        // The finishing has what is left of the build's time and a fixed
        // allowance: nothing of a build waits beyond this.
        let finish_until = deadline + self.work.waits().finish_allowance;
        let text = env::read_lockfile(&spec.lockfile)?;
        let info = lock_hosts::read(spec.kind, &text)?;
        info.check(&self.work.builds.allowed_hosts)?;
        let (image, image_id, settings) = self.build_image(spec)?;
        let env_dir = self.layout.environment(&spec.key);
        let scratch = env_dir.join(SCRATCH);

        // The project, written by the Hub into a directory of its own.
        let staging = self.staging(&note.build);
        let log_path = crate::logs::build_log(self.layout, spec.build_id);
        {
            let (staging, log_path) = (staging.clone(), log_path.clone());
            let line = format!(
                "building environment {} ({}) with {} {}",
                spec.key,
                spec.kind.as_str(),
                spec.interpreter.path.display(),
                spec.interpreter.version
            );
            files::call(move || {
                match std::fs::remove_dir_all(&staging) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                for dir in ["cache", "home", "tmp", "project"] {
                    std::fs::create_dir_all(staging.join(dir))?;
                }
                if let Some(parent) = log_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                crate::logs::append_line(&log_path, &line)
            })
            .await
            .map_err(|e| io_error("cannot make the build's project directory", &e))?;
        }
        let proxy = BuildProxy::start(settings.allowed_hosts.clone(), log_path.clone())
            .await
            .map_err(|e| io_error("cannot start the build's proxy", &e))?;
        // In a pod the agent offers the proxy on its own loopback port
        // and carries each connection to the Hub.
        let port = if self.on.is_some() {
            BUILD_RELAY_PORT
        } else {
            proxy.port()
        };
        let inputs = BuildInputs {
            spec,
            info: &info,
            lockfile_text: &text,
            env_dir: &env_dir,
            build_dir: &staging,
            log: &log_path,
            proxy_port: port,
            settings: &settings,
        };
        let job = match spec.kind {
            EnvKind::PythonUvLock | EnvKind::PythonPylock => python_uv::job(&inputs),
            EnvKind::RRenv => r_renv::job(&inputs),
            // Refused at plan (RS-32, EL-20); nothing reaches a build.
            EnvKind::RustCargo => Err(crate::env::rust_cargo::not_built_yet()),
            EnvKind::ElixirMix => Err(crate::env::elixir_mix::built_in_two_phases()),
            EnvKind::PrebuiltBinary => Err(crate::env::uploaded_program_refused()),
        };
        let job = match job {
            Ok(job) => job,
            Err(e) => {
                proxy.stop().await;
                return Err(e);
            }
        };
        let (from, to) = (
            staging.to_string_lossy().into_owned(),
            scratch.to_string_lossy().into_owned(),
        );
        let moved = |text: &str| text.replace(&from, &to);
        let commands: Vec<Vec<String>> = job
            .steps
            .iter()
            .map(|step| {
                std::iter::once(step.program.to_string_lossy().into_owned())
                    .chain(step.args.iter().map(|a| moved(a)))
                    .collect()
            })
            .collect();
        let step_env: BTreeMap<String, String> =
            job.env.iter().map(|(k, v)| (k.clone(), moved(v))).collect();
        let workdir = PathBuf::from(moved(&job.workdir.to_string_lossy()));
        let run = Run {
            spec,
            image: &image,
            image_id: image_id.as_deref(),
            mount,
            staging: &staging,
            scratch: &scratch,
            commands: &commands,
            env: &step_env,
            workdir: &workdir,
            log_path: &log_path,
            proxy_port: proxy.port(),
            deadline,
        };
        // The pods' output goes into the build's log, and from there, kept
        // within its limit, to the caller.
        let from = {
            let log_path = log_path.clone();
            files::call(move || Ok(std::fs::metadata(log_path)?.len()))
                .await
                .unwrap_or(0)
        };
        let followed = crate::logs::FollowedBuild::start(&log_path, from, sink);
        let ran = self.run_steps(&run, note).await;
        let report = proxy.stop().await;
        followed.finish().await;
        let (last, outcome) = ran?;
        let concluded = Concluded {
            spec,
            settings: &settings,
            note,
            report: &report,
            log_path: &log_path,
            finish_until,
        };
        self.conclude(&concluded, last, outcome)
            .await
            .map(|summary| (image, summary))
    }

    /// What follows the commands: the failure's error, or the finishing,
    /// which ends by [`Concluded::finish_until`].
    async fn conclude(
        &self,
        c: &Concluded<'_>,
        last: Option<Held<'_>>,
        outcome: Outcome,
    ) -> Result<Summary> {
        let (spec, note) = (c.spec, c.note);
        match outcome {
            Outcome::Done => {}
            Outcome::TimedOut => {
                return Err(Error::new(
                    ErrorCode::RestoreTimeout,
                    format!(
                        "the build did not finish within {} seconds. Raise the build time \
                         limit, or look at the build log for what it was doing",
                        self.work.builds.timeout.as_secs()
                    ),
                ));
            }
            Outcome::Failed { step, code } => {
                let tail = env::log_tail(c.log_path, 4096);
                return Err(env::classify_failure(step, code, &tail, c.report));
            }
        }
        let Some(last) = last else {
            return Err(refused("the build ran no command"));
        };
        let env_dir = self.layout.environment(&spec.key);
        self.work.hook(false, &last.id, &env_dir);
        // The agent has half of what is left, so that a maintenance pod
        // has time when it does not answer.
        let left = c
            .finish_until
            .saturating_duration_since(tokio::time::Instant::now());
        let wait = self.work.waits().finish.min(left / 2);
        let said = self.finish_by_agent(&last.id, &env_dir, wait).await;
        let (said, maintained) = match said {
            Ok(counts) => {
                self.work.hook(true, &last.id, &env_dir);
                (Some(counts), None)
            }
            Err(Finish::Refused(error)) => return Err(error),
            Err(Finish::NoAnswer(why)) => {
                tracing::warn!(
                    build = %note.build,
                    "the agent of the build's pod did not finish the environment ({why}); a \
                     maintenance pod does"
                );
                // C30: no other pod mounts the tree while it is finished.
                // The build's pod is deleted and shown gone first.
                self.end(&last.id).await?;
                let done = self
                    .finish_by_maintenance(spec, note, &env_dir, c.finish_until)
                    .await?;
                (None, Some(done))
            }
        };
        // The pod that finished the tree: its row takes the result, and
        // it is ended whatever follows.
        let finisher = maintained
            .as_ref()
            .map_or_else(|| last.id.clone(), |done| done.pod.id.clone());
        let read = tokio::time::timeout_at(
            c.finish_until,
            self.finished_tree(c, &finisher, said, &env_dir),
        )
        .await
        .unwrap_or_else(|_| Err(self.finish_late()));
        let ended = self.end(&finisher).await;
        drop(maintained);
        let summary = read?;
        // The environment is finished only when no pod has its tree
        // mounted to write.
        ended?;
        Ok(summary)
    }

    fn finish_late(&self) -> Error {
        Error::new(
            ErrorCode::RestoreTimeout,
            format!(
                "the environment was not finished within the build's time limit of {} seconds \
                 and the {} seconds a finishing has beyond it",
                self.work.builds.timeout.as_secs(),
                self.work.waits().finish_allowance.as_secs()
            ),
        )
    }

    /// The Hub's own reading of the finished tree, the result written to
    /// the row of the pod that finished it, and the launch scripts.
    async fn finished_tree(
        &self,
        c: &Concluded<'_>,
        finisher: &InstanceId,
        said: Option<(u64, u64)>,
        env_dir: &Path,
    ) -> Result<Summary> {
        // The directory that holds the tree opened first, no link
        // followed, the same rules and limits.
        let summary = match self
            .volume()?
            .check_tree(env_dir, ENV_LIMITS)
            .await
            .map_err(|e| self.volume_error("the finished environment cannot be read", &e))?
        {
            Ok(summary) => summary,
            Err(refusal) => {
                return Err(Error::new(
                    ErrorCode::RestorePackageBuildFailed,
                    format!("the environment the build made is refused: {refusal}"),
                ));
            }
        };
        if let Some((entries, bytes)) = said
            && (entries, bytes) != (summary.entries, summary.bytes)
        {
            return Err(refused(format!(
                "the environment changed after it was finished: the agent counted {entries} \
                 entries and {bytes} bytes, the Hub {} and {}",
                summary.entries, summary.bytes
            )));
        }
        // C30: the result is in the row of the pod that finished before
        // that pod or any directory is deleted.
        let result = json!({
            "what": "environment",
            "by": if said.is_some() { "agent" } else { "maintenance" },
            "entries": summary.entries,
            "bytes": summary.bytes,
        })
        .to_string();
        if !self.remote.record_finish(finisher, &result).await? {
            // The row is closed, holds another result, or is another
            // holder's: nothing says in the database that this tree was
            // finished, and it is not taken as finished.
            return Err(Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                "the result of the environment's finishing could not be written to its pod's \
                 row, which was closed or taken meanwhile; the environment is not taken as \
                 finished",
            ));
        }
        let scripts = if c.spec.kind == EnvKind::RRenv {
            c.settings.r_scripts.clone()
        } else {
            c.settings.python_scripts.clone()
        };
        #[cfg(feature = "host-pod")]
        self.work
            .paused_at(super::tasks::PausePoint::BeforeScripts)
            .await;
        let env_dir = env_dir.to_path_buf();
        // Under the claims' lock, while the note is still this build's:
        // never into a tree another process removed, or made again.
        self.while_noted(c.note, "the launch scripts cannot be written", move || {
            for (name, text) in &scripts {
                let plain = !name.is_empty()
                    && name != "."
                    && name != ".."
                    && !name.contains(['/', '\\', '\0']);
                if !plain {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("`{name}` is not a file name"),
                    ));
                }
                env::write_in_env(&env_dir, Some(env::SCRIPT_DIR), name, text.as_bytes())?;
            }
            Ok(())
        })
        .await?;
        Ok(summary)
    }

    /// Asks the agent of the pod to finish the environment (C30).
    async fn finish_by_agent(
        &self,
        pod: &InstanceId,
        env_dir: &Path,
        wait: Duration,
    ) -> std::result::Result<(u64, u64), Finish> {
        #[cfg(feature = "host-pod")]
        if self.work.agent_mute.load(Ordering::SeqCst) {
            return Err(Finish::NoAnswer("muted by the test".to_owned()));
        }
        let ask = json!({
            "type": "finish",
            "what": "environment",
            "path": env_dir,
            "remove": [SCRATCH],
            "max_bytes": ENV_LIMITS.max_bytes,
            "max_entries": ENV_LIMITS.max_entries,
            "max_depth": ENV_LIMITS.max_depth,
        });
        let answer = self
            .remote
            .request(pod, ask, wait)
            .await
            .map_err(|e| Finish::NoAnswer(e.message))?;
        let text = |name: &str| answer.get(name).and_then(serde_json::Value::as_str);
        let number = |name: &str| answer.get(name).and_then(serde_json::Value::as_u64);
        match text("type") {
            Some("finished") => match (number("entries"), number("bytes")) {
                (Some(entries), Some(bytes)) => Ok((entries, bytes)),
                _ => Err(Finish::NoAnswer("its answer has no counts".to_owned())),
            },
            Some("error") if text("code") == Some("agent.finish_failed") => {
                let message = text("message").unwrap_or("no reason given").to_owned();
                // What the tree holds is the bundle's; anything else is
                // the volume's or the agent's.
                Err(match text("refusal") {
                    Some("content" | "limit") => Finish::Refused(Error::new(
                        ErrorCode::RestorePackageBuildFailed,
                        format!("the environment the build made is refused: {message}"),
                    )),
                    Some("no_space") => Finish::Refused(Error::new(
                        ErrorCode::StorageNoSpace,
                        format!("the environment could not be finished: {message}"),
                    )),
                    _ => Finish::NoAnswer(message),
                })
            }
            _ => Err(Finish::NoAnswer(
                "its answer is not one to `finish`".to_owned(),
            )),
        }
    }

    /// The finishing by a maintenance pod, as the build's id, when the
    /// agent of the build's pod did not answer (C30), by `until`. The pod
    /// is answered as it ended, not deleted: its row takes the result.
    async fn finish_by_maintenance(
        &self,
        spec: &EnvironmentSpec,
        note: &Note,
        env_dir: &Path,
        until: tokio::time::Instant,
    ) -> Result<Maintained<'_>> {
        let mount = self.tree_mount(&spec.key, env_dir)?;
        let words = [
            openseat_agent::maintain::FINISH_ENVIRONMENT.to_owned(),
            env_dir.to_string_lossy().into_owned(),
            ENV_LIMITS.max_bytes.to_string(),
            ENV_LIMITS.max_entries.to_string(),
            ENV_LIMITS.max_depth.to_string(),
            SCRATCH.to_owned(),
        ];
        let covered = self.work.holds_room(&room_name(&note.key));
        let done = self
            .maintain_held(note.space, note.uid, mount, &words, Some(until), covered)
            .await
            .map_err(|e| {
                if tokio::time::Instant::now() >= until {
                    self.finish_late()
                } else {
                    e
                }
            })?;
        let error = match done.status {
            0 => return Ok(done),
            code if code == i32::from(openseat_agent::maintain::STATUS_REFUSED) => Error::new(
                ErrorCode::RestorePackageBuildFailed,
                "the environment the build made is refused: it breaks a rule or a limit \
                     of an environment's tree",
            ),
            code => refused(format!(
                "a maintenance pod could not finish the environment (status {code})"
            )),
        };
        let _ = self.end(&done.pod.id).await;
        Err(error)
    }

    /// Writes the build's scratch into the tree: its directories and the
    /// project's files, each by a call that follows no link.
    async fn write_scratch(&self, note: &Note, staging: &Path, scratch: &Path) -> Result<()> {
        let volume = self.volume()?;
        let wrong =
            |e: std::io::Error| self.volume_error("the build's project cannot be written", &e);
        let project = staging.join("project");
        let listed = files::call(move || {
            let mut found = Vec::new();
            for entry in std::fs::read_dir(&project)? {
                let entry = entry?;
                if entry.file_type()?.is_file()
                    && let Some(name) = entry.file_name().to_str()
                {
                    found.push((name.to_owned(), std::fs::read(entry.path())?));
                }
            }
            Ok(found)
        })
        .await
        .map_err(wrong)?;
        let bootstrap = staging.join("bootstrap-lib").is_dir();
        let scratch = scratch.to_path_buf();
        // Under the claims' lock, while the note is still this build's.
        self.while_noted(note, "the build's project cannot be written", move || {
            volume.make_dir_blocking(&scratch)?;
            for dir in ["cache", "home", "tmp", "project", "bootstrap-lib"] {
                if dir == "bootstrap-lib" && !bootstrap {
                    continue;
                }
                volume.make_dir_blocking(&scratch.join(dir))?;
            }
            for (name, bytes) in &listed {
                volume.write_file_blocking(&scratch.join("project"), name, bytes)?;
            }
            Ok(())
        })
        .await
    }

    /// The commands of a build, one pod each. The last pod is returned
    /// with a build that succeeded: its agent finishes the environment.
    async fn run_steps<'a>(
        &'a self,
        run: &Run<'_>,
        note: &mut Note,
    ) -> Result<(Option<Held<'a>>, Outcome)> {
        let env_dir = self.layout.environment(&run.spec.key);
        // The tree: made by the Hub before any pod mounts it (C55). What
        // lies there without a record is no finished environment.
        if !self.still_noted(note).await? {
            return Err(Self::note_lost(&note.key));
        }
        self.remove_dir(run.spec.space_id, &env_dir, run.mount, Some(note.uid), true)
            .await?;
        let volume = self.volume()?;
        let tree = env_dir.clone();
        self.while_noted(
            note,
            "a directory of the volume cannot be made",
            move || volume.make_dir_blocking(&tree),
        )
        .await?;
        let python = run.spec.kind != EnvKind::RRenv;
        // `uv venv` wants an empty directory: the scratch follows it.
        let scratch_before = usize::from(python);
        let count = run.commands.len();
        for (number, command) in run.commands.iter().enumerate() {
            if number == scratch_before {
                self.write_scratch(note, run.staging, run.scratch).await?;
            }
            let (env, workdir) = if number < scratch_before {
                (before_scratch(run.env), PathBuf::from("/tmp"))
            } else {
                (run.env.clone(), run.workdir.to_path_buf())
            };
            let (pod, end) = self.run_step(run, note, command, env, workdir).await?;
            // A pod of a build that failed is ended, and shown gone, by
            // the discarding that follows.
            match (pod, end) {
                (Some(pod), TaskEnd::Exited(0)) if number + 1 == count => {
                    return Ok((Some(pod), Outcome::Done));
                }
                // Shown gone before the next pod mounts the tree.
                (Some(pod), TaskEnd::Exited(0)) => self.end(&pod.id).await?,
                (None, TaskEnd::Exited(0)) | (_, TaskEnd::TimedOut) => {
                    return Ok((None, Outcome::TimedOut));
                }
                (_, TaskEnd::Exited(code)) => {
                    return Ok((
                        None,
                        Outcome::Failed {
                            step: number,
                            code: Some(code),
                        },
                    ));
                }
                (_, TaskEnd::Killed(why)) => {
                    let _ = crate::logs::append_line(run.log_path, &format!("the build: {why}"));
                    return Ok((
                        None,
                        Outcome::Failed {
                            step: number,
                            code: None,
                        },
                    ));
                }
            }
        }
        Ok((None, Outcome::Done))
    }

    /// One command in one build pod, to its end as the cluster reports
    /// it; its output goes to the build's log and to the caller. The
    /// pod's start counts in the build's time: one that is not made by
    /// the deadline is answered as timed out, with no pod.
    async fn run_step<'a>(
        &'a self,
        run: &Run<'_>,
        note: &mut Note,
        command: &[String],
        env: BTreeMap<String, String>,
        workdir: PathBuf,
    ) -> Result<(Option<Held<'a>>, TaskEnd)> {
        let id = InstanceId::new();
        let log_dir = self.layout.build_logs().join(id.as_str());
        note.pods.push(id.clone());
        if let Err(e) = self.write_note(note, false).await {
            // Not made: the note names no pod that is not.
            note.pods.pop();
            return Err(e);
        }
        self.make_dir(&log_dir).await?;
        let (memory_bytes, cpu_millis) = self.work.build_sizes;
        let task = Task {
            kind: PodKind::Build,
            space: note.space,
            uid: note.uid,
            image: run.image.to_owned(),
            image_id: run.image_id.map(str::to_owned),
            command: command.to_vec(),
            env,
            workdir,
            mounts: vec![run.mount.clone(), Mount::build_log(id.as_str(), &log_dir)],
            log_dir: Some(log_dir.clone()),
            memory_bytes,
            cpu_millis,
            proxy_port: self.on.is_some().then_some(BUILD_RELAY_PORT),
            run: None,
            purpose: format!("build {}", note.build),
        };
        let started = tokio::time::timeout_at(run.deadline, self.start_with(id, &task, true)).await;
        let Ok(started) = started else {
            return Ok((None, TaskEnd::TimedOut));
        };
        let pod = match started {
            Ok(pod) => pod,
            // A command that cannot be run is the build's failure.
            Err(e) if e.code == ErrorCode::InstanceExitedAtStart => {
                let _ = crate::logs::append_line(run.log_path, &e.message);
                return Err(Error::new(ErrorCode::RestorePackageBuildFailed, e.message));
            }
            Err(e) => return Err(e),
        };
        let relay = self
            .on
            .is_some()
            .then(|| self.relay_proxy(&pod.id, run.proxy_port));
        let volume = self.volume()?;
        let name = openseat_agent::logs::LOG_NAME;
        let forwarded = Arc::new(AtomicU64::new(0));
        // The caller follows the build's log.
        let pass = |line: &crate::logs::LogLine, log: &Path| {
            let _ = crate::logs::append_line(log, &line.text);
        };
        let follower = {
            let mut stream = volume.read_log(&log_dir, name, 0, true);
            let (log, forwarded) = (run.log_path.to_path_buf(), forwarded.clone());
            AbortOnDrop::spawn(async move {
                while let Some(line) = stream.next().await {
                    pass(&line, &log);
                    forwarded.store(line.next_offset, Ordering::SeqCst);
                }
            })
        };
        let end = self.wait(&pod.id, run.deadline).await;
        // The log's owner syncs it once a second (S5 C72): what the
        // command wrote last is there after that.
        tokio::time::sleep(self.log_settle()).await;
        follower.stop().await;
        if let Some(relay) = relay {
            relay.stop().await;
        }
        let mut rest = volume.read_log(&log_dir, name, forwarded.load(Ordering::SeqCst), false);
        while let Some(line) = rest.next().await {
            pass(&line, run.log_path);
        }
        Ok((Some(pod), end?))
    }

    fn log_settle(&self) -> Duration {
        if self.on.is_some() {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(150)
        }
    }

    /// Carries the connections a build's pod makes to its agent's proxy
    /// port on to the Hub's package proxy, on this host's loopback.
    fn relay_proxy(&self, pod: &InstanceId, port: u16) -> AbortOnDrop {
        let (remote, pod) = (self.remote.streams(), pod.clone());
        AbortOnDrop::spawn(async move {
            loop {
                // A new connection to the agent has streams of its own.
                if let Ok(Some(mut incoming)) = remote.incoming(&pod).await {
                    tokio::spawn(async move {
                        while let Some(mut one) = incoming.recv().await {
                            if one.kind != "proxy" {
                                continue;
                            }
                            tokio::spawn(async move {
                                match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                                    Ok(mut to) => {
                                        let _ =
                                            tokio::io::copy_bidirectional(&mut one.stream, &mut to)
                                                .await;
                                    }
                                    Err(e) => tracing::warn!(
                                        "a build's connection was not carried to the package \
                                         proxy of its build (port {port}): {e}"
                                    ),
                                }
                            });
                        }
                    });
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
    }
}

/// What the finishing of a build is given.
struct Concluded<'a> {
    spec: &'a EnvironmentSpec,
    settings: &'a BuildSettings,
    note: &'a Note,
    report: &'a ProxyReport,
    log_path: &'a Path,
    /// When the whole of the build, its finishing included, is over.
    finish_until: tokio::time::Instant,
}

/// What a build's commands are run with.
struct Run<'a> {
    spec: &'a EnvironmentSpec,
    image: &'a str,
    /// The id the image was examined with (C58).
    image_id: Option<&'a str>,
    mount: &'a Mount,
    staging: &'a Path,
    scratch: &'a Path,
    commands: &'a [Vec<String>],
    env: &'a BTreeMap<String, String>,
    workdir: &'a Path,
    log_path: &'a Path,
    /// The port of the Hub's package proxy on this host.
    proxy_port: u16,
    deadline: tokio::time::Instant,
}

/// Why the agent did not finish an environment.
enum Finish {
    /// The tree is refused: the build's failure.
    Refused(Error),
    /// No answer that says so: a maintenance pod is asked.
    NoAnswer(String),
}

/// The variables of a command that runs before the scratch is there: its
/// home and temporary directory are the pod's own `/tmp`, and it has no
/// cache.
fn before_scratch(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = env.clone();
    env.insert("HOME".to_owned(), "/tmp".to_owned());
    env.insert("TMPDIR".to_owned(), "/tmp".to_owned());
    if env.remove("UV_CACHE_DIR").is_some() {
        env.insert("UV_NO_CACHE".to_owned(), "1".to_owned());
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_before_the_scratch_uses_none_of_it() {
        let mut env = BTreeMap::new();
        env.insert(
            "HOME".to_owned(),
            "/d/envs/k.1/.openseat-build/home".to_owned(),
        );
        env.insert(
            "UV_CACHE_DIR".to_owned(),
            "/d/envs/k.1/.openseat-build/cache".to_owned(),
        );
        env.insert("LANG".to_owned(), "C.UTF-8".to_owned());
        let early = before_scratch(&env);
        assert!(early.values().all(|v| !v.contains(SCRATCH)), "{early:?}");
        assert_eq!(early["UV_NO_CACHE"], "1");
        assert_eq!(early["LANG"], "C.UTF-8");
    }

    #[test]
    fn a_record_and_a_note_are_read_back() {
        let note = Note {
            key: "k".repeat(64),
            build: "b".to_owned(),
            uid: 170_000,
            space: SpaceId::new(),
            pods: vec![InstanceId::new()],
            process: Some("0123456789abcdef".to_owned()),
            member: Some("member-1".to_owned()),
            written_at: Some(1_797_000_000_000),
        };
        let text = serde_json::to_string(&note).unwrap();
        assert_eq!(serde_json::from_str::<Note>(&text).unwrap(), note);
        // A note of an earlier writer without pods.
        let bare = json!({"key": "k", "build": "b", "uid": 1, "space": note.space});
        assert!(
            serde_json::from_value::<Note>(bare)
                .unwrap()
                .pods
                .is_empty()
        );
    }
}
