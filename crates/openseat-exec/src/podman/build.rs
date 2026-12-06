//! Environments on the `podman` kind (piece 4.3-G, C8, C87).
//!
//! An environment is built in place, in `data/envs/<key>`, inside the
//! image its key names, by build containers of the role `build`:
//!
//! 1.  Under the key's lock, `taking_up` first (C129(2)); then what a
//!     build of the key that was cut off left is put right (its note).
//! 2.  A finished environment is reused when the Hub's record of it is
//!     there and maintenance finds its tree finished (the runtime user's,
//!     0555). A record without its tree is forgotten and the environment
//!     is built again.
//! 3.  A build takes a turn from the Hub's build slots and its own
//!     container id: the lowest of `build_uids` that no build of this
//!     process holds. A note (`building-<key>.json` in the Hub's
//!     `<data dir>/podman-envs`) names the build id and the id, so that a
//!     build the Hub's stop cut off is removed by its heal.
//! 4.  The Hub writes the build's project (the lockfile, the project file
//!     of a `uv.lock`, the launch scripts) into a directory of its own and
//!     maintenance unpacks it into the scratch tree `data/envs/build-<id>`,
//!     given to the build's id. Maintenance makes `data/envs/<key>` the
//!     build's, 0755.
//! 5.  The build's proxy listens on a Unix socket in `<RUN_ROOT>/b/<name>`
//!     with C91's entries (the runtime user and the build's host id may
//!     pass; the socket is the build's to connect to). The build has no
//!     network: `shim relay` inside listens on `127.0.0.1:3128` and
//!     carries each connection to that socket (C8).
//! 6.  One build container per step (`uv venv`, `uv sync` or `uv pip sync`,
//!     then the launch scripts copied in by the image's interpreter), each
//!     compared with its plan before it starts, waited for within what is
//!     left of `builds.timeout`, and deleted.
//! 7.  Maintenance's `finish-build` checks the tree and makes it the
//!     runtime user's and read-only (C87). Then the Hub writes its record.
//!
//! A failure removes what the build made (the environment's tree, the
//! scratch tree, the build's directories and log); so does a build whose
//! caller went away, by a task that holds the key's lock to its end.
//!
//! Only the cache strategy `none` exists, so every build has a cache of
//! its own in its scratch tree. R environments are refused until the R
//! image of the tests exists (C108), and so are the content type's own
//! build steps, which would read the bundle inside the build.

use super::{Live, PodmanBackend, lock, translate};
use crate::backend::{EnvKind, EnvironmentRef, EnvironmentSpec, LogSink, ReplaceCheck, io_error};
use crate::build_proxy::BuildProxy;
use crate::env::{self, BuildInputs, BuildJob, EnvRecord, Platform, lock_hosts, python_uv};
use crate::podman::api::{ApiError, ImageInspect};
use crate::podman::maint::{self, MaintOp, RUNTIME_ID, Tree};
use crate::podman::spec::{
    Category, ContainerPlan, DATA_ROOT, HUB_LABEL, MAKER_LABEL, Mount, Net, RUN_ROOT, Role,
};
use crate::podman::{drift, establish, ids, rundir};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::paths::BUILD_RELAY_PORT;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The label of a build container that holds its build's id.
pub const BUILD_LABEL: &str = "openseat.build";
/// The label of a build container that holds its container id.
pub const BUILD_UID_LABEL: &str = "openseat.build-uid";
/// What the names of a build's container, runtime directory, proxy
/// directory and log begin with.
pub const BUILD_PREFIX: &str = "openseat-build-";
/// What the scratch tree of a build is named after, in `data/envs`.
pub const SCRATCH_PREFIX: &str = "build-";
/// The Hub's directory of its records and notes of environments on this
/// kind, in its data directory: never mounted in a container.
pub const RECORDS_DIR: &str = "podman-envs";
/// The Hub's directory of the projects of builds under way, in its data
/// directory.
pub const PROJECTS_DIR: &str = "podman-builds";
/// The name of the proxy's socket in its directory.
pub const PROXY_SOCKET: &str = "p";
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
}

impl BuildNote {
    /// The name of the build's runtime directory, proxy directory and log;
    /// its containers' names add the step's number.
    pub fn name(&self) -> String {
        format!("{BUILD_PREFIX}{}", self.build)
    }

    /// The scratch tree's name in `data/envs`.
    pub fn scratch(&self) -> String {
        format!("{SCRATCH_PREFIX}{}", self.build)
    }
}

/// The builds of one entry of the kind.
#[derive(Debug, Default)]
pub struct Builds {
    /// One build or removal of a key at a time. Entries are kept.
    keys: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The container ids builds of this process hold.
    uids: Mutex<BTreeSet<u32>>,
    /// The build containers of this process that are made and not yet
    /// deleted, by name: housekeeping leaves them.
    pub running: Mutex<BTreeSet<String>>,
}

impl Builds {
    fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.keys).entry(key.to_owned()).or_default().clone()
    }

    /// The lowest id of `range` no build holds.
    fn take_uid(&self, (first, last): (u32, u32)) -> Option<u32> {
        let mut held = lock(&self.uids);
        let uid = (first..=last).find(|u| !held.contains(u))?;
        held.insert(uid);
        Some(uid)
    }

    fn give_back(&self, uid: u32) {
        lock(&self.uids).remove(&uid);
    }
}

/// Whether `key` is an environment key: 64 lower-case hexadecimal digits.
pub fn is_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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

fn now_secs(left: Duration) -> u64 {
    left.as_secs().max(1)
}

/// Writes `bytes` to `path` whole: a new file beside it, then renamed.
fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn not_found_ok(r: std::io::Result<()>) -> std::io::Result<()> {
    match r {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

impl PodmanBackend {
    fn records_dir(&self) -> PathBuf {
        self.settings.layout.data_dir().join(RECORDS_DIR)
    }

    fn record_path(&self, key: &str) -> PathBuf {
        self.records_dir().join(format!("{key}.json"))
    }

    fn note_path(&self, key: &str) -> PathBuf {
        self.records_dir().join(format!("building-{key}.json"))
    }

    fn project_dir(&self, build: &str) -> PathBuf {
        self.settings
            .layout
            .data_dir()
            .join(PROJECTS_DIR)
            .join(build)
    }

    /// The Hub's record of the finished environment `key`.
    pub fn env_record(&self, key: &str) -> Option<PodmanRecord> {
        if !is_key(key) {
            return None;
        }
        let text = std::fs::read_to_string(self.record_path(key)).ok()?;
        serde_json::from_str::<PodmanRecord>(&text)
            .ok()
            .filter(|r| r.record.key == key)
    }

    fn note(&self, key: &str) -> Option<BuildNote> {
        let text = std::fs::read_to_string(self.note_path(key)).ok()?;
        serde_json::from_str::<BuildNote>(&text)
            .ok()
            .filter(|n| n.key == key && maint::is_name(&n.build))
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
        not_found_ok(std::fs::remove_file(path)).map_err(|e| io_error(what, &e))
    }

    /// The keys a cut-off build left a note of.
    fn noted_keys(&self) -> Vec<String> {
        crate::hub_dir::list(&self.records_dir())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|f| {
                f.strip_prefix("building-")
                    .and_then(|r| r.strip_suffix(".json"))
                    .map(str::to_owned)
            })
            .filter(|k| is_key(k))
            .collect()
    }

    /// Removes `name` in `data/envs` by maintenance.
    async fn remove_env_entry(&self, live: &Live, name: &str) -> Result<()> {
        live.maint
            .run_ok(
                &MaintOp::Remove {
                    name: name.to_owned(),
                },
                &Tree::Category(Category::Envs),
                None,
                TREE_LIMIT,
            )
            .await
            .map_err(|e| self.maint_error("an environment's tree", e))
    }

    /// Removes everything the build of `note` made, its containers first.
    /// The note goes only when all of it is gone.
    async fn discard_build(&self, live: &Live, note: &BuildNote) -> Result<()> {
        let containers = live
            .client
            .list(BUILD_LABEL, &note.build)
            .await
            .map_err(|e| self.api_error("the build's containers cannot be listed", &e))?;
        for c in containers
            .iter()
            .filter(|c| c.labels.get(HUB_LABEL) == Some(&live.hub_label))
        {
            let _ = live.client.kill(&c.id, 9).await;
            match live.client.delete(&c.id).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                Err(e) => return Err(self.api_error("a build's container", &e)),
            }
        }
        self.remove_env_entry(live, &note.key).await?;
        self.remove_env_entry(live, &note.scratch()).await?;
        let (trees, name, project) = (
            self.host.trees.clone(),
            note.name(),
            self.project_dir(&note.build),
        );
        maint::blocking(move || {
            let _ = rundir::remove(&trees.run_i, &name);
            let _ = rundir::remove(&trees.run_b, &name);
            let _ = std::fs::remove_file(trees.logs.join(format!("{name}.log")));
            let _ = std::fs::remove_dir_all(&project);
        })
        .await
        .map_err(|e| Error::new(ErrorCode::BackendRuntimeRefused, e.to_string()))?;
        self.builds.give_back(note.uid);
        self.forget(
            &self.note_path(&note.key),
            "cannot remove the note of a build",
        )
    }

    /// Puts right what a cut-off build of `key` left. Under the key's lock.
    async fn heal_locked(&self, key: &str) -> Result<()> {
        let Some(note) = self.note(key) else {
            return Ok(());
        };
        let live = self.live()?;
        // The record of a build that was cut off is not believed.
        self.forget(
            &self.record_path(key),
            "cannot remove an environment's record",
        )?;
        self.discard_build(&live, &note).await
    }

    pub(super) async fn heal_key(&self, key: &str) -> Result<()> {
        if !is_key(key) {
            return Ok(());
        }
        let held = self.builds.key_lock(key);
        let _held = held.lock().await;
        self.heal_locked(key).await
    }

    pub(super) async fn heal_every(&self) -> Vec<(String, Error)> {
        let mut failed = Vec::new();
        for key in self.noted_keys() {
            if let Err(e) = self.heal_key(&key).await {
                failed.push((key, e));
            }
        }
        failed
    }

    pub(super) async fn remove_env(
        &self,
        key: &str,
        still_unused: Option<ReplaceCheck>,
    ) -> Result<()> {
        if !is_key(key) {
            return Ok(());
        }
        let held = self.builds.key_lock(key);
        let _held = held.lock().await;
        if let Some(check) = &still_unused {
            check.run().await?;
        }
        self.heal_locked(key).await?;
        if self.env_record(key).is_none() && !self.record_path(key).exists() {
            // Nothing the Hub built; a tree without record is removed too.
            if let Ok(live) = self.live() {
                return self.remove_env_entry(&live, key).await;
            }
            return Ok(());
        }
        let live = self.live()?;
        // The record first: a tree partly removed is never believed.
        self.forget(
            &self.record_path(key),
            "cannot remove an environment's record",
        )?;
        self.remove_env_entry(&live, key).await
    }

    /// The image `id` as configured, with its verdict, from the last
    /// look at the images; looked at again when it is not known.
    async fn image_of(
        &self,
        id: &str,
    ) -> Result<(
        openseat_types::config::ImageConfig,
        std::result::Result<Platform, String>,
    )> {
        if let Some(found) = lock(&self.resolved).get(id).cloned() {
            return Ok(found);
        }
        crate::backend::Backend::images(self).await?;
        lock(&self.resolved).get(id).cloned().ok_or_else(|| {
            Error::new(
                ErrorCode::BackendImageMissing,
                format!(
                    "the image `{id}` is not what any `[[images]]` entry of the backend `{}` \
                     refers to now; deploy again so that an image is chosen anew",
                    self.settings.name
                ),
            )
        })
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
        if spec.kind == EnvKind::RRenv {
            return Err(r_refused());
        }
        if !spec.steps.is_empty() {
            return Err(crate::error::unsupported_here(
                "a content type's own build steps do not run on a `podman` backend in this \
                 release; deploy this content on a backend of another kind",
            ));
        }
        if !is_key(&spec.key) {
            return Err(Error::new(
                ErrorCode::BackendRuntimeRefused,
                "an environment key is 64 hexadecimal digits",
            ));
        }
        let live = self.live()?;
        let key = spec.key.clone();
        let held = self.builds.key_lock(&key).lock_owned().await;
        if let Some(taking_up) = &spec.taking_up {
            taking_up.run().await?;
        }
        // Nothing is ever moved aside on this kind: the image's id is in
        // the key, so a new platform is a new key.
        if let Some(replacing) = &spec.before_replacing {
            drop(replacing.take_hold());
        }
        self.heal_locked(&key).await?;
        let path = self.settings.layout.environment(&key);
        if self.env_record(&key).is_some() {
            let finished = live
                .maint
                .run(
                    &MaintOp::HasDir {
                        name: key.clone(),
                        uid: RUNTIME_ID,
                        gid: RUNTIME_ID,
                        mode: 0o555,
                    },
                    &Tree::Category(Category::Envs),
                    None,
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
                Some(maint::status::NOTHING) => {
                    self.forget(
                        &self.record_path(&key),
                        "cannot remove an environment's record",
                    )?;
                }
                _ => {
                    self.forget(
                        &self.record_path(&key),
                        "cannot remove an environment's record",
                    )?;
                    self.remove_env_entry(&live, &key).await?;
                }
            }
        }
        let (config, verdict) = self.image_of(&image).await?;
        let platform = verdict.map_err(|why| {
            Error::new(
                ErrorCode::BackendImageUnusable,
                format!("the image `{}` cannot be used: {why}", config.name),
            )
        })?;
        let found = live
            .client
            .image_inspect(&image)
            .await
            .map_err(|e| match e {
                ApiError::Status { code: 404, .. } => Error::new(
                    ErrorCode::BackendImageMissing,
                    format!(
                        "the image `{}` ({image}) is not in the runtime user's storage; nothing is \
                     pulled. Load or build it as the runtime user",
                        config.name
                    ),
                ),
                e => self.api_error("cannot inspect the environment's image", &e),
            })?;
        let _slot = self
            .settings
            .slots
            .0
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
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
                        "every id of `build_uids` of the backend `{}` is held by a build; wait \
                         for one to end, or widen the range",
                        self.settings.name
                    ),
                )
            })?;
        let note = BuildNote {
            key: key.clone(),
            build: spec.build_id.to_string(),
            uid,
        };
        if let Err(e) = self.write_note(&note) {
            self.builds.give_back(uid);
            return Err(e);
        }
        // A caller that goes away leaves the discard to a task that holds
        // the key's lock to its end.
        let mut guard = Discard {
            backend: self,
            live: Some(live.clone()),
            note: note.clone(),
            held: Some(held),
        };
        let built = self
            .build_in(&live, &spec, &config, &found, &note, &sink)
            .await;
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
                let written = write_whole(
                    &self.record_path(&key),
                    &serde_json::to_vec(&record).unwrap_or_default(),
                )
                .map_err(|e| io_error("cannot write the environment's record", &e));
                match written {
                    Ok(()) => self.finish_note(&live, &note).await,
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        guard.live = None;
        match outcome {
            Ok(()) => Ok(EnvironmentRef {
                key,
                path,
                reused: false,
            }),
            Err(e) => {
                if let Err(also) = self.discard_build(&live, &note).await {
                    tracing::warn!(
                        backend = %self.settings.name,
                        key = %key,
                        "what a failed build made is left for its heal: {also}"
                    );
                }
                Err(e)
            }
        }
    }

    /// Removes what a finished build no longer needs, then its note.
    async fn finish_note(&self, live: &Live, note: &BuildNote) -> Result<()> {
        self.remove_env_entry(live, &note.scratch()).await?;
        let (trees, name, project) = (
            self.host.trees.clone(),
            note.name(),
            self.project_dir(&note.build),
        );
        let _ = maint::blocking(move || {
            let _ = rundir::remove(&trees.run_i, &name);
            let _ = rundir::remove(&trees.run_b, &name);
            let _ = std::fs::remove_file(trees.logs.join(format!("{name}.log")));
            let _ = std::fs::remove_dir_all(&project);
        })
        .await;
        self.builds.give_back(note.uid);
        self.forget(
            &self.note_path(&note.key),
            "cannot remove the note of a build",
        )
    }

    /// The build itself, steps 4 to 7 of the module's list.
    async fn build_in(
        &self,
        live: &Live,
        spec: &EnvironmentSpec,
        image: &openseat_types::config::ImageConfig,
        found: &ImageInspect,
        note: &BuildNote,
        sink: &LogSink,
    ) -> Result<()> {
        let started = Instant::now();
        let timeout = self.settings.builds.timeout;
        let text = env::read_lockfile(&spec.lockfile)?;
        let info = lock_hosts::read(spec.kind, &text)?;
        info.check(&self.settings.builds.allowed_hosts)?;
        let mut settings = self.settings.builds.clone();
        settings.uv = image
            .tools
            .get("uv")
            .map(|dir| dir.join("uv"))
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::BackendImageUnusable,
                    format!(
                        "the image `{}` has no tool `uv`, which builds its Python environments",
                        image.name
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
        let project = self.project_dir(&note.build);
        let _ = std::fs::remove_dir_all(&project);
        for dir in ["cache", "home", "tmp", "project", "scripts"] {
            std::fs::create_dir_all(project.join(dir))
                .map_err(|e| io_error("cannot make the build's project directory", &e))?;
        }
        let scratch_in = format!("{DATA_ROOT}/data/envs/{}", note.scratch());
        let env_in = env_in(&spec.key);
        let name = note.name();
        let log = self.host.trees.logs.join(format!("{name}.log"));
        let log_in = format!("{DATA_ROOT}/logs/{name}.log");
        let inputs = BuildInputs {
            spec,
            info: &info,
            lockfile_text: &text,
            env_dir: Path::new(&env_in),
            build_dir: &project,
            log: Path::new(&log_in),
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
        let work_dir = translate(&pairs, &job.workdir.to_string_lossy());

        // The trees: what an earlier build left goes, the scratch tree is
        // the build's with the project in it, the environment's is the
        // build's and empty.
        self.remove_env_entry(live, &spec.key).await?;
        self.remove_env_entry(live, &note.scratch()).await?;
        let envs = Tree::Category(Category::Envs);
        for (entry, mode) in [(note.scratch(), 0o700), (spec.key.clone(), 0o755)] {
            live.maint
                .run_ok(
                    &MaintOp::Mkdir {
                        name: entry,
                        uid: note.uid,
                        gid: note.uid,
                        mode,
                    },
                    &envs,
                    None,
                    crate::podman::trees::SHORT_LIMIT,
                )
                .await
                .map_err(|e| self.maint_error("the build's trees", e))?;
            if mode == 0o700 {
                live.maint
                    .cross_in(
                        &project,
                        &Tree::Env(note.scratch()),
                        (note.uid, note.uid),
                        self.settings.bundle_limits,
                        TREE_LIMIT,
                    )
                    .await
                    .map_err(|e| self.maint_error("the build's project", e))?;
            }
        }
        // The runtime directory (its environment file), the log, the
        // proxy's directory and socket.
        let (run_i, run_b, runtime_uid, hub_uid) = (
            self.host.trees.run_i.clone(),
            self.host.trees.run_b.clone(),
            live.runtime.0,
            self.host.hub.0,
        );
        let (made_name, made_log) = (name.clone(), log.clone());
        let listener = maint::blocking(
            move || -> std::io::Result<std::os::unix::net::UnixListener> {
                rundir::make_run_dir(&run_i, &made_name, runtime_uid, host_uid, hub_uid)?;
                establish::make_log(&made_log)?;
                let _ = rundir::remove(&run_b, &made_name);
                rundir::make_socket_dir(&run_b, &made_name, runtime_uid, host_uid)?;
                let dir = run_b.join(&made_name);
                let listener = std::os::unix::net::UnixListener::bind(dir.join(PROXY_SOCKET))?;
                rundir::open_socket_to(&dir, PROXY_SOCKET, host_uid)?;
                Ok(listener)
            },
        )
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
        .map_err(|e| self.owner_io_error("cannot make the build's directories", &e))?;
        let proxy = BuildProxy::serve_unix(settings.allowed_hosts.clone(), log.clone(), listener)
            .map_err(|e| io_error("cannot start the build's proxy", &e))?;
        let _ = crate::logs::append_line(
            &log,
            &format!(
                "building environment {} ({}) with {} {} in the image `{}`",
                spec.key,
                spec.kind.as_str(),
                spec.interpreter.path.display(),
                spec.interpreter.version,
                image.name
            ),
        );
        let image_env = super::image_env(&found.config.env);
        let memory = self.settings.build_limits.memory_bytes;
        let mut outcome = Ok(());
        for (number, command) in steps.iter().enumerate() {
            let Some(left) = timeout.checked_sub(started.elapsed()) else {
                outcome = Err(timed_out(timeout));
                break;
            };
            let run_dir = self.host.trees.run_i.join(&name);
            let written_env = step_env.clone();
            let wrote = maint::blocking(move || -> std::io::Result<()> {
                let dir = rustix::fs::open(
                    &run_dir,
                    rustix::fs::OFlags::DIRECTORY
                        | rustix::fs::OFlags::NOFOLLOW
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                )?;
                rundir::remove_env(&run_dir);
                rundir::write_env(dir.as_fd(), &written_env, host_uid)
            })
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
            if let Err(e) = wrote {
                outcome = Err(self.owner_io_error("cannot write the build's environment file", &e));
                break;
            }
            let run_in = format!("{RUN_ROOT}/i/{name}");
            let mut shim_args: Vec<String> = [
                "relay".to_owned(),
                "--socket".to_owned(),
                format!("{RUN_ROOT}/b/{name}/{PROXY_SOCKET}"),
                "--port".to_owned(),
                BUILD_RELAY_PORT.to_string(),
                "--log".to_owned(),
                log_in.clone(),
                "--env".to_owned(),
                format!("{run_in}/{}", rundir::ENV_FILE),
                "--deadline".to_owned(),
                now_secs(left).to_string(),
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
                mounts: vec![
                    same(env_in.clone(), true),
                    same(scratch_in.clone(), true),
                    same(run_in, true),
                    same(format!("{RUN_ROOT}/b/{name}"), false),
                    same(log_in.clone(), true),
                ],
                tmp_bytes: super::tmp_bytes(memory),
                limits: self.settings.build_limits,
                network: Net::None,
                labels: BTreeMap::from([
                    (HUB_LABEL.to_owned(), live.hub_label.clone()),
                    (MAKER_LABEL.to_owned(), self.maker.clone()),
                    (BUILD_LABEL.to_owned(), note.build.clone()),
                    (BUILD_UID_LABEL.to_owned(), note.uid.to_string()),
                ]),
                shim_args,
                stop_timeout: BUILD_STOP,
                capabilities: Vec::new(),
            };
            match self.run_step(live, &plan, left).await {
                Ok(0) => {}
                Ok(code) if code == 137 && started.elapsed() >= timeout => {
                    outcome = Err(timed_out(timeout));
                    break;
                }
                Ok(code) => {
                    let tail = env::log_tail(&log, 4096);
                    outcome = Err(env::classify_failure(
                        number,
                        Some(code),
                        &tail,
                        &proxy.report(),
                    ));
                    break;
                }
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        let _ = proxy.stop().await;
        // The build's lines, for its caller.
        let tail = std::fs::read_to_string(&log).unwrap_or_default();
        for line in tail.lines() {
            sink.line(line);
        }
        outcome?;
        live.maint
            .run_ok(
                &MaintOp::FinishBuild,
                &Tree::Env(spec.key.clone()),
                None,
                TREE_LIMIT,
            )
            .await
            .map_err(|e| {
                let e = self.maint_error("the environment's tree", e);
                Error::new(
                    ErrorCode::RestorePackageBuildFailed,
                    format!(
                        "the environment could not be finished; it breaks the rules of a \
                         finished tree or could not be made read-only: {}",
                        e.message
                    ),
                )
            })
    }

    /// One build container: made, compared with its plan, started,
    /// waited for within `left`, and deleted. Its exit status.
    async fn run_step(&self, live: &Live, plan: &ContainerPlan, left: Duration) -> Result<i32> {
        lock(&self.builds.running).insert(plan.name.clone());
        let created = match live.client.create(plan).await {
            Ok(created) => created,
            Err(e) => {
                if matches!(e, ApiError::LeftOver { .. }) {
                    let _ = live.client.delete(&plan.name).await;
                }
                lock(&self.builds.running).remove(&plan.name);
                return Err(self.api_error("the build's container was not made", &e));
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
        let deleted = matches!(
            live.client.delete(&created.id).await,
            Ok(()) | Err(ApiError::Status { code: 404, .. })
        );
        if deleted {
            lock(&self.builds.running).remove(&plan.name);
        }
        outcome
    }

    /// `platform_changed` on this kind: never, for a finished environment
    /// (the image's id is in its key).
    pub(super) fn env_platform_changed(&self, key: &str) -> Option<bool> {
        self.env_record(key).map(|_| false)
    }

    /// The names a build container of `labels` holds: whether housekeeping
    /// leaves it.
    pub(super) fn build_held(&self, name: &str) -> bool {
        lock(&self.builds.running).contains(name)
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

/// Discards a build whose caller went away, in a task that holds the
/// key's lock to its end.
struct Discard<'a> {
    backend: &'a PodmanBackend,
    live: Option<Arc<Live>>,
    note: BuildNote,
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for Discard<'_> {
    fn drop(&mut self) {
        let Some(live) = self.live.take() else {
            return;
        };
        let held = self.held.take();
        let note = self.note.clone();
        // What `discard_build` does, without the backend: the containers
        // by their build's label, the trees by maintenance. The note stays
        // for the heal when any of it fails.
        let (trees, project, note_path) = (
            self.backend.host.trees.clone(),
            self.backend.project_dir(&note.build),
            self.backend.note_path(&note.key),
        );
        let running: Vec<String> = lock(&self.backend.builds.running)
            .iter()
            .filter(|n| n.starts_with(&note.name()))
            .cloned()
            .collect();
        self.backend.builds.give_back(note.uid);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let _held = held;
            let mut done = true;
            for name in running {
                let _ = live.client.kill(&name, 9).await;
                done &= matches!(
                    live.client.delete(&name).await,
                    Ok(()) | Err(ApiError::Status { code: 404, .. })
                );
            }
            for entry in [note.key.clone(), note.scratch()] {
                done &= live
                    .maint
                    .run_ok(
                        &MaintOp::Remove { name: entry },
                        &Tree::Category(Category::Envs),
                        None,
                        TREE_LIMIT,
                    )
                    .await
                    .is_ok();
            }
            let name = note.name();
            let _ = rundir::remove(&trees.run_i, &name);
            let _ = rundir::remove(&trees.run_b, &name);
            let _ = std::fs::remove_file(trees.logs.join(format!("{name}.log")));
            let _ = std::fs::remove_dir_all(&project);
            if done {
                let _ = std::fs::remove_file(note_path);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn keys_are_64_hexadecimal_digits() {
        assert!(is_key(&"ab".repeat(32)));
        assert!(!is_key(&"AB".repeat(32)));
        assert!(!is_key("ab"));
    }
}
