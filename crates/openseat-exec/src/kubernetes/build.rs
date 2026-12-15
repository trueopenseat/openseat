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
//! 4.  The build takes a turn from the Hub's build slots and a user id of
//!     `build_uids` that no build holds: the lowest whose claim file
//!     (`uid-<id>`, made exclusively) is not there. A note
//!     (`building-<name>.json`) names the build, its id, its space and
//!     each pod before it is made.
//! 5.  The Hub makes the tree's directory (2770, the volume's group; C55)
//!     and, inside it, the build's scratch `.openseat-build` with the
//!     project: the lockfile and, for a `uv.lock`, the project file. A
//!     build pod mounts the tree read-write and its log's directory
//!     `logs/builds/<pod>`, and nothing else; it runs as the build's id
//!     with the network label `deny` and the agent's proxy port, which
//!     the Hub answers with its package proxy.
//! 6.  Each command's end is read from the cluster (C31), within what is
//!     left of `builds.timeout` on the Hub's clock. Its output is read
//!     from the log by opening it again for each look, no link followed,
//!     and written to the build's log and to the caller.
//! 7.  **Finishing** (C30). The Hub asks the agent of the last pod, which
//!     has the tree mounted, to `finish`: the scratch is removed and
//!     stage 1's checks made. An agent that does not answer is replaced
//!     by a maintenance pod that does the same as the build's id. The Hub
//!     then reads the tree itself, no link followed, checks the same
//!     rules and limits, and compares what it counted with the agent's.
//!     The result is written to the pod's row before the pod or any
//!     directory is deleted; then the launch scripts, and the record.
//!
//! A failure discards what the build made: its pods, the tree (by a
//! maintenance pod where the Hub may not remove it), its logs'
//! directories and its id. What could not be removed stays named by the
//! note, for the next call for the key and for [`Ctx::heal_env`]. A
//! caller that went away leaves the same: its pods are ended by the next
//! sweep, and the note is acted on by the next call.

use super::pod::{Mount, PodKind};
use super::tasks::{Ctx, Held, Task, TaskEnd};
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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

/// How long the agent has to finish an environment.
pub const FINISH_WAIT: Duration = Duration::from_secs(600);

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
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn refused(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeRefused, message.into())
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

    fn uid_path(&self, uid: u32) -> PathBuf {
        self.records_dir().join(format!("uid-{uid}"))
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

    /// A user id of `build_uids` that no build holds: the lowest whose
    /// claim file is not there. Where pods are host processes, the Hub's.
    async fn take_uid(&self, key: &str) -> Result<u32> {
        if self.on.is_none() {
            return Ok(rustix::process::getuid().as_raw());
        }
        let (first, last) = self.work.build_uids;
        let dir = self.records_dir();
        for uid in first..=last {
            if lock(&self.work.held_uids).contains(&uid) {
                continue;
            }
            let (path, dir, text) = (self.uid_path(uid), dir.clone(), key.to_owned());
            let made = files::call(move || {
                use std::io::Write;
                std::fs::create_dir_all(&dir)?;
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                {
                    Ok(mut file) => {
                        file.write_all(text.as_bytes())?;
                        file.sync_all()?;
                        Ok(true)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                    Err(e) => Err(e),
                }
            })
            .await
            .map_err(|e| self.kept("claim of a build's user id", &e))?;
            if made {
                lock(&self.work.held_uids).insert(uid);
                return Ok(uid);
            }
        }
        Err(crate::error::busy(
            "builds",
            "every user id of `build_uids` is held by a build; raise the range or wait",
        ))
    }

    /// Gives a build's user id back, when its claim file names `key`.
    async fn give_uid(&self, uid: u32, key: &str) -> Result<()> {
        if self.on.is_none() {
            return Ok(());
        }
        let (path, key) = (self.uid_path(uid), key.to_owned());
        files::call(move || match std::fs::read_to_string(&path) {
            Ok(text) if text == key => match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            },
            // Another build's, or none.
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        })
        .await
        .map_err(|e| self.kept("claim of a build's user id", &e))?;
        lock(&self.work.held_uids).remove(&uid);
        Ok(())
    }

    /// The image a build's pods run, and the settings with the image's
    /// own tools. Where pods are host processes there is no image.
    fn build_image(&self, spec: &EnvironmentSpec) -> Result<(String, BuildSettings)> {
        let mut settings = self.work.builds.clone();
        let Some(on) = self.on else {
            return Ok((String::new(), settings));
        };
        let missing = |why: String| Error::new(ErrorCode::BackendImageMissing, why);
        let Some(named) = spec.image.as_deref().filter(|i| !i.is_empty()) else {
            return Err(missing(
                "the environment names no image, and a build's pod runs in one".to_owned(),
            ));
        };
        let image = on
            .images
            .iter()
            .find(|i| i.name == named || i.reference == named)
            .ok_or_else(|| missing(format!("`{named}` is none of the configured images")))?;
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
        Ok((image.reference.clone(), settings))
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
            .0
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| refused("the build slots are closed"))?;
        let uid = self.take_uid(&spec.key).await?;
        let mut note = Note {
            key: spec.key.clone(),
            build: spec.build_id.to_string(),
            uid,
            space: spec.space_id,
            pods: Vec::new(),
        };
        let built = async {
            self.write_kept(self.note_path(&note.key), &note, "note")
                .await?;
            let (image, summary) = self.build(&spec, &mut note, &mount, &sink).await?;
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
            self.write_kept(self.record_path(&spec.key), &record, "record")
                .await
        }
        .await;
        match built {
            Ok(()) => {
                // The build's own leftovers; the tree stays.
                if let Err(e) = self.discard(&note, true).await {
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
                if let Err(e) = self.discard(&note, false).await {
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

    /// Removes what a build made, from its note: its pods (each confirmed
    /// gone), its logs' directories and its project; the tree too unless
    /// `keep_tree`; then its id is given back and the note removed. An
    /// error leaves the note.
    async fn discard(&self, note: &Note, keep_tree: bool) -> Result<()> {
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
        let staging = self.staging(&note.build);
        files::call(move || match std::fs::remove_dir_all(&staging) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        })
        .await
        .map_err(|e| self.kept("project of a build", &e))?;
        if !keep_tree {
            let env_dir = self.layout.environment(&note.key);
            let mount = self.tree_mount(&note.key, &env_dir)?;
            self.remove_dir(note.space, &env_dir, &mount, Some(note.uid))
                .await?;
        }
        self.give_uid(note.uid, &note.key).await?;
        forget(self.note_path(&note.key))
            .await
            .map_err(|e| self.kept("note", &e))
    }

    async fn heal_locked(&self, key: &str) -> Result<()> {
        match self.note(key).await? {
            // A record beside the note: the build ended, and only its
            // leftovers were not removed.
            Some(note) => {
                let finished = self.env_record(key).await?.is_some();
                self.discard(&note, finished).await
            }
            None => Ok(()),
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
        let note = Note {
            key: key.to_owned(),
            build: format!("removal-{}", InstanceId::new()),
            uid: record.uid,
            space: record.space,
            pods: Vec::new(),
        };
        self.write_kept(self.note_path(key), &note, "note").await?;
        forget(self.record_path(key))
            .await
            .map_err(|e| self.kept("record", &e))?;
        self.discard(&note, false).await
    }

    /// Whether the Hub has a record of the environment. The platform is
    /// the image, which is in the key, so a finished environment was never
    /// built for another.
    pub fn env_finished(&self, key: &str) -> bool {
        parse_tree_name(key).is_some() && self.record_path(key).is_file()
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
        let text = env::read_lockfile(&spec.lockfile)?;
        let info = lock_hosts::read(spec.kind, &text)?;
        info.check(&self.work.builds.allowed_hosts)?;
        let (image, settings) = self.build_image(spec)?;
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
            mount,
            staging: &staging,
            scratch: &scratch,
            commands: &commands,
            env: &step_env,
            workdir: &workdir,
            log_path: &log_path,
            proxy_port: proxy.port(),
            deadline,
            sink,
        };
        let ran = self.run_steps(&run, note).await;
        let report = proxy.stop().await;
        let (last, outcome) = ran?;
        self.conclude(spec, &settings, note, last, outcome, &report, &log_path)
            .await
            .map(|summary| (image, summary))
    }

    /// What follows the commands: the failure's error, or the finishing.
    #[allow(clippy::too_many_arguments)]
    async fn conclude(
        &self,
        spec: &EnvironmentSpec,
        settings: &BuildSettings,
        note: &Note,
        last: Option<Held<'_>>,
        outcome: Outcome,
        report: &ProxyReport,
        log_path: &Path,
    ) -> Result<Summary> {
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
                let tail = env::log_tail(log_path, 4096);
                return Err(env::classify_failure(step, code, &tail, report));
            }
        }
        let Some(last) = last else {
            return Err(refused("the build ran no command"));
        };
        let env_dir = self.layout.environment(&spec.key);
        let said = self.finish_by_agent(&last.id, &env_dir).await;
        let said = match said {
            Ok(counts) => Some(counts),
            Err(Finish::Refused(error)) => return Err(error),
            Err(Finish::NoAnswer(why)) => {
                tracing::warn!(
                    build = %note.build,
                    "the agent of the build's pod did not finish the environment ({why}); a \
                     maintenance pod does"
                );
                self.finish_by_maintenance(spec, note, &env_dir).await?;
                None
            }
        };
        // The Hub's own reading of the tree: the directory that holds it
        // opened first, no link followed, the same rules and limits.
        let summary = match self
            .volume()?
            .check_tree(&env_dir, ENV_LIMITS)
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
        // C30: the result is in the pod's row before the pod or any
        // directory is deleted.
        let result = json!({
            "what": "environment",
            "by": if said.is_some() { "agent" } else { "maintenance" },
            "entries": summary.entries,
            "bytes": summary.bytes,
        })
        .to_string();
        self.remote.record_finish(&last.id, &result).await?;
        let scripts = if spec.kind == EnvKind::RRenv {
            settings.r_scripts.clone()
        } else {
            settings.python_scripts.clone()
        };
        files::call(move || {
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
        .await
        .map_err(|e| self.volume_error("the launch scripts cannot be written", &e))?;
        self.end(&last.id).await?;
        Ok(summary)
    }

    /// Asks the agent of the pod to finish the environment (C30).
    async fn finish_by_agent(
        &self,
        pod: &InstanceId,
        env_dir: &Path,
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
            .request(pod, ask, FINISH_WAIT)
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
    /// agent of the build's pod did not answer (C30).
    async fn finish_by_maintenance(
        &self,
        spec: &EnvironmentSpec,
        note: &Note,
        env_dir: &Path,
    ) -> Result<()> {
        let mount = self.tree_mount(&spec.key, env_dir)?;
        let words = [
            openseat_agent::maintain::FINISH_ENVIRONMENT.to_owned(),
            env_dir.to_string_lossy().into_owned(),
            ENV_LIMITS.max_bytes.to_string(),
            ENV_LIMITS.max_entries.to_string(),
            ENV_LIMITS.max_depth.to_string(),
            SCRATCH.to_owned(),
        ];
        match self.maintain(note.space, note.uid, mount, &words).await? {
            0 => Ok(()),
            code if code == i32::from(openseat_agent::maintain::STATUS_REFUSED) => Err(Error::new(
                ErrorCode::RestorePackageBuildFailed,
                "the environment the build made is refused: it breaks a rule or a limit \
                     of an environment's tree",
            )),
            code => Err(refused(format!(
                "a maintenance pod could not finish the environment (status {code})"
            ))),
        }
    }

    /// Writes the build's scratch into the tree: its directories and the
    /// project's files, each by a call that follows no link.
    async fn write_scratch(&self, staging: &Path, scratch: &Path) -> Result<()> {
        let volume = self.volume()?;
        let wrong =
            |e: std::io::Error| self.volume_error("the build's project cannot be written", &e);
        self.make_dir(scratch).await?;
        for dir in ["cache", "home", "tmp", "project", "bootstrap-lib"] {
            if dir == "bootstrap-lib" && !staging.join(dir).is_dir() {
                continue;
            }
            self.make_dir(&scratch.join(dir)).await?;
        }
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
        for (name, bytes) in listed {
            volume
                .write_file(&scratch.join("project"), &name, bytes)
                .await
                .map_err(wrong)?;
        }
        Ok(())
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
        self.remove_dir(run.spec.space_id, &env_dir, run.mount, Some(note.uid))
            .await?;
        self.make_dir(&env_dir).await?;
        let python = run.spec.kind != EnvKind::RRenv;
        // `uv venv` wants an empty directory: the scratch follows it.
        let scratch_before = usize::from(python);
        let count = run.commands.len();
        for (number, command) in run.commands.iter().enumerate() {
            if number == scratch_before {
                self.write_scratch(run.staging, run.scratch).await?;
            }
            let (env, workdir) = if number < scratch_before {
                (before_scratch(run.env), PathBuf::from("/tmp"))
            } else {
                (run.env.clone(), run.workdir.to_path_buf())
            };
            let (pod, end) = self.run_step(run, note, command, env, workdir).await?;
            match end {
                TaskEnd::Exited(0) if number + 1 == count => {
                    return Ok((Some(pod), Outcome::Done));
                }
                TaskEnd::Exited(0) => self.end(&pod.id).await?,
                TaskEnd::Exited(code) => {
                    self.end(&pod.id).await?;
                    return Ok((
                        None,
                        Outcome::Failed {
                            step: number,
                            code: Some(code),
                        },
                    ));
                }
                TaskEnd::Killed(why) => {
                    self.end(&pod.id).await?;
                    let _ = crate::logs::append_line(run.log_path, &format!("the build: {why}"));
                    return Ok((
                        None,
                        Outcome::Failed {
                            step: number,
                            code: None,
                        },
                    ));
                }
                TaskEnd::TimedOut => {
                    self.end(&pod.id).await?;
                    return Ok((None, Outcome::TimedOut));
                }
            }
        }
        Ok((None, Outcome::Done))
    }

    /// One command in one build pod, to its end as the cluster reports
    /// it; its output goes to the build's log and to the caller.
    async fn run_step<'a>(
        &'a self,
        run: &Run<'_>,
        note: &mut Note,
        command: &[String],
        env: BTreeMap<String, String>,
        workdir: PathBuf,
    ) -> Result<(Held<'a>, TaskEnd)> {
        let id = InstanceId::new();
        let log_dir = self.layout.build_logs().join(id.as_str());
        note.pods.push(id.clone());
        self.write_kept(self.note_path(&note.key), note, "note")
            .await?;
        self.make_dir(&log_dir).await?;
        let (memory_bytes, cpu_millis) = self.work.build_sizes;
        let task = Task {
            kind: PodKind::Build,
            space: note.space,
            uid: note.uid,
            image: run.image.to_owned(),
            command: command.to_vec(),
            env,
            workdir,
            mounts: vec![run.mount.clone(), Mount::build_log(id.as_str(), &log_dir)],
            log_dir: Some(log_dir.clone()),
            memory_bytes,
            cpu_millis,
            proxy_port: self.on.is_some().then_some(BUILD_RELAY_PORT),
            purpose: format!("build {}", note.build),
        };
        let pod = match self.start_with(id, &task).await {
            Ok(pod) => pod,
            // A command that cannot be run is the build's failure.
            Err(e) if e.code == ErrorCode::InstanceExitedAtStart => {
                let _ = crate::logs::append_line(run.log_path, &e.message);
                run.sink.line(&e.message);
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
        let pass = |line: &crate::logs::LogLine, sink: &LogSink, log: &Path| {
            let _ = crate::logs::append_line(log, &line.text);
            sink.line(&line.text);
        };
        let follower = {
            let mut stream = volume.read_log(&log_dir, name, 0, true);
            let (sink, log, forwarded) = (
                run.sink.clone(),
                run.log_path.to_path_buf(),
                forwarded.clone(),
            );
            AbortOnDrop::spawn(async move {
                while let Some(line) = stream.next().await {
                    pass(&line, &sink, &log);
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
            pass(&line, run.sink, run.log_path);
        }
        Ok((pod, end?))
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
                                if let Ok(mut to) =
                                    tokio::net::TcpStream::connect(("127.0.0.1", port)).await
                                {
                                    let _ = tokio::io::copy_bidirectional(&mut one.stream, &mut to)
                                        .await;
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

/// What a build's commands are run with.
struct Run<'a> {
    spec: &'a EnvironmentSpec,
    image: &'a str,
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
    sink: &'a LogSink,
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
