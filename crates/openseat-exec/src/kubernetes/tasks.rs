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

use super::files::{Removal, Volume};
use super::kind::OnCluster;
use super::pod::{Content, Mount, PodKind};
use crate::backend::{ExitReason, Status};
use crate::env::{BuildSettings, BuildSlots};
use crate::remote::cluster::{Expected, PodPlan, PodShape};
use crate::remote::machine::Remote;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::paths::Layout;
use openseat_types::remote::{RemoteKind, RemoteState};
use openseat_types::settings::Network;
use openseat_types::spec::{InstanceMetadata, InstanceSpec, Limits};
use openseat_types::units::ByteSize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How many maintenance pods one backend runs at once.
pub const MAINTENANCE_MOST: usize = 4;

/// How long one maintenance pod may take.
pub const MAINTENANCE_LIMIT: Duration = Duration::from_secs(600);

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

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the kind keeps for builds and for its work on the volume.
pub struct Work {
    pub(super) builds: BuildSettings,
    pub(super) slots: BuildSlots,
    pub(super) build_uids: (u32, u32),
    /// The memory in bytes and the CPU in thousandths of a build's pod.
    pub(super) build_sizes: (u64, u64),
    /// The build ids running builds hold (C18).
    pub(super) held_uids: Mutex<BTreeSet<u32>>,
    pub(super) key_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    space_locks: Mutex<HashMap<SpaceId, Arc<tokio::sync::Mutex<()>>>>,
    maintenance: Arc<tokio::sync::Semaphore>,
    /// The pods of this piece that this process started and has not
    /// ended: the sweep of leftovers leaves them alone.
    live: Mutex<BTreeSet<InstanceId>>,
    /// Directories the node made that the Hub could not remove (C55).
    strays: Mutex<BTreeSet<String>>,
    /// Where the pods are host processes: the agent's program, which is a
    /// maintenance pod's command.
    pub(super) host_agent: Option<PathBuf>,
    /// The tests' stand-in for a writer that took the group's rights
    /// away: a removal of one of these paths is answered as denied for as
    /// long as the directory holds anything.
    #[cfg(feature = "host-pod")]
    deny_full: Mutex<BTreeSet<PathBuf>>,
    /// The tests' stand-in for an agent that does not answer `finish`.
    #[cfg(feature = "host-pod")]
    pub(super) agent_mute: std::sync::atomic::AtomicBool,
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
            held_uids: Mutex::default(),
            key_locks: Mutex::default(),
            space_locks: Mutex::default(),
            maintenance: Arc::new(tokio::sync::Semaphore::new(MAINTENANCE_MOST)),
            live: Mutex::default(),
            strays: Mutex::default(),
            host_agent: None,
            #[cfg(feature = "host-pod")]
            deny_full: Mutex::default(),
            #[cfg(feature = "host-pod")]
            agent_mute: std::sync::atomic::AtomicBool::new(false),
        }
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

    fn space_lock(&self, space: SpaceId) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.space_locks).entry(space).or_default().clone()
    }

    /// The directories the node made and the Hub could not remove (C55).
    pub fn strays_left(&self) -> Vec<String> {
        lock(&self.strays).iter().cloned().collect()
    }

    /// For tests: a removal of `path` is answered as denied while the
    /// directory holds anything, as when a writer took the group's rights
    /// away: the Hub removes it only once a maintenance pod emptied it.
    #[cfg(feature = "host-pod")]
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

    #[cfg(feature = "host-pod")]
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

    #[cfg(not(feature = "host-pod"))]
    fn denied_by_test(&self, _path: &Path) -> bool {
        false
    }
}

/// A pod that is not an instance.
#[derive(Clone, Debug)]
pub struct Task {
    pub kind: PodKind,
    pub space: SpaceId,
    /// The user id its containers run as.
    pub uid: u32,
    /// The application's image; empty for the agent's own.
    pub image: String,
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
    /// What it is for, in its row and its annotation.
    pub purpose: String,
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
}

fn refused(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeRefused, message.into())
}

fn unavailable(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeUnavailable, message.into())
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
            None => uid == rustix::process::getuid().as_raw(),
        }
    }

    fn plan(&self, spec: &InstanceSpec, task: &Task) -> Result<PodPlan> {
        let id = &spec.instance_id;
        let Some(on) = self.on else {
            let mut plan = host_plan(self.layout, spec)?;
            if let Some(dir) = &task.log_dir {
                plan.log_dir.clone_from(dir);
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
            version: String::new(),
            network_open: false,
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
        };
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
            app_socket: self.layout.instance_socket(id),
            run_dir: self.layout.instance_run_dir(id),
            log_dir: task.log_dir.clone().unwrap_or_default(),
            shape: PodShape {
                containers: Vec::new(),
                volumes: Vec::new(),
                uid: task.uid,
                fixed: BTreeMap::new(),
            },
            expected: Expected {
                uid: Some(task.uid),
                gid: Some(settings.volume_group),
                architecture: Some(super::kind::reported_architecture(&settings.architecture)),
                readonly_root: Some(true),
                no_new_privs: Some(true),
                cap_eff: Some(super::kind::NO_CAPABILITIES.to_owned()),
                apparmor: (profile != super::pod::RUNTIME_DEFAULT).then(|| profile.to_owned()),
                mounts: Some(expected),
            },
            content: Some(Arc::new(content)),
        })
    }

    /// Makes the pod of a task and waits for its application's first
    /// word. On a failure the machine has deleted the pod and closed its
    /// row.
    pub async fn start(&self, task: &Task) -> Result<Held<'_>> {
        self.start_with(InstanceId::new(), task).await
    }

    /// [`Ctx::start`] for a pod whose id the caller chose, to name its
    /// log's directory and to note it before it is made.
    pub async fn start_with(&self, id: InstanceId, task: &Task) -> Result<Held<'_>> {
        if !self.may_run_as(task.uid) {
            return Err(refused(format!(
                "a pod is never run as the user id {}: it is in neither `space_uids` nor \
                 `build_uids`",
                task.uid
            )));
        }
        let kind = match task.kind {
            PodKind::Build => RemoteKind::Build,
            _ => RemoteKind::Maintenance,
        };
        let spec = spec_of(&id, task);
        let plan = self.plan(&spec, task)?;
        lock(&self.work.live).insert(id.clone());
        let held = Held {
            work: self.work,
            id: id.clone(),
        };
        match self.remote.start_as(kind, &spec, plan).await {
            Ok(()) => Ok(held),
            Err(mut error) => {
                // Whatever the start left is the machine's to end.
                let _ = self.remote.stop(&id, Duration::ZERO).await;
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

    /// Deletes the pod and closes its row.
    pub async fn end(&self, id: &InstanceId) -> Result<()> {
        self.remote.stop(id, Duration::ZERO).await
    }

    /// Ends the pods of this piece that no call of this process holds:
    /// what a Hub that stopped part way left. Their rows say what they
    /// are; an instance's row is never touched here.
    pub async fn sweep(&self) -> Result<()> {
        let cfg = self.remote.config();
        let rows = self.remote.records().list(Some(&cfg.backend), true).await?;
        for row in rows {
            let ours = matches!(row.kind, RemoteKind::Build | RemoteKind::Maintenance)
                && row.state != RemoteState::Closed
                && !lock(&self.work.live).contains(&row.id);
            if ours {
                let _ = self.remote.stop(&row.id, Duration::ZERO).await;
            }
        }
        Ok(())
    }

    /// One maintenance pod: `words` after `--maintain`, as `uid`, with
    /// `mount` as its one directory. At most [`MAINTENANCE_MOST`] at
    /// once; the caller holds the space's turn. Answers the exit status.
    pub async fn maintain(
        &self,
        space: SpaceId,
        uid: u32,
        mount: Mount,
        words: &[String],
    ) -> Result<i32> {
        let _turn = self
            .work
            .maintenance
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| unavailable("the Hub is shutting down"))?;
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
            command,
            env: BTreeMap::new(),
            workdir: mount.path().to_path_buf(),
            mounts: vec![mount],
            log_dir: None,
            memory_bytes: MAINTENANCE_MEMORY,
            cpu_millis: MAINTENANCE_CPU_MILLIS,
            proxy_port: None,
            purpose: "maintenance".to_owned(),
        };
        let pod = self.start(&task).await?;
        let end = self
            .wait(&pod.id, tokio::time::Instant::now() + MAINTENANCE_LIMIT)
            .await;
        let ended = self.end(&pod.id).await;
        match end? {
            TaskEnd::Exited(code) => ended.map(|()| code),
            TaskEnd::Killed(why) => Err(refused(format!("a maintenance pod did not end: {why}"))),
            TaskEnd::TimedOut => Err(crate::error::busy(
                "maintenance",
                "a maintenance pod did not end within its time limit",
            )),
        }
    }

    /// Removes the tree at `path`, a directory a pod may mount as
    /// `mount`. The Hub removes it itself; where a writer took the
    /// group's rights away, a maintenance pod empties it as that writer
    /// (`writer`, or whoever owns what is in it), and the Hub removes it
    /// then. The caller holds the space's turn.
    pub async fn remove_dir(
        &self,
        space: SpaceId,
        path: &Path,
        mount: &Mount,
        writer: Option<u32>,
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
            match self.maintain(space, uid, mount.clone(), &words).await {
                Ok(0) => {}
                Ok(code) => {
                    last = Some(refused(format!(
                        "a maintenance pod could not empty `{}` (status {code})",
                        mount.sub_path()
                    )))
                }
                Err(e) => last = Some(e),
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

    /// `prepare_space`: the space's data directory, made by the Hub
    /// before any pod mounts it.
    pub async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        let turn = self.work.space_lock(space);
        let _turn = turn.lock().await;
        let data = self.layout.space_data(space);
        self.make_dir(&data).await?;
        Ok(data)
    }

    /// `remove_space`: the space's pods, then its data directory, then
    /// the directory that held it. Whether the directories are the
    /// space's is the caller's to know from its rows (C40); who owns the
    /// files proves nothing on this volume. Safe to repeat.
    pub async fn remove_space(&self, space: SpaceId) -> Result<()> {
        let turn = self.work.space_lock(space);
        let _turn = turn.lock().await;
        // Its pods first: nothing may write while its data is removed.
        let cfg = self.remote.config();
        let rows = self.remote.records().list(Some(&cfg.backend), true).await?;
        for row in rows.iter().filter(|r| r.space_id == space) {
            if matches!(row.kind, RemoteKind::Run) {
                continue;
            }
            self.remote.stop(&row.id, Duration::ZERO).await?;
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
        self.remove_dir(space, &data, &mount, writer).await?;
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
    InstanceSpec {
        instance_id: id.clone(),
        space_id: task.space,
        version_id: VersionId::new(),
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
        network: Network::Deny,
        metadata: InstanceMetadata {
            instance_id: id.clone(),
            space_id: task.space,
            version_id: VersionId::new(),
            spec_hash: task.purpose.clone(),
            started_at: now_ms(),
            user_id: None,
        },
        image: None,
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
}
