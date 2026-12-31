//! The `kubernetes` kind, for services (stage 6, piece 6.1-D1): a backend
//! whose instances are pods of a cluster, each reached through the agent
//! in it.
//!
//! The work of an instance is the remote kind's machine
//! ([`crate::remote::machine::Remote`]): record first, create, compare,
//! connect, push the environment (§6). This module is what stands around
//! it: the pod an instance's spec becomes (§2), the directories of the
//! volume it mounts and the refusal of one the Hub did not make (C55), and
//! the answer of every method of the trait (§1, C24). None is left to a
//! default.
//!
//! Builds and the spaces' directories are `tasks` and `build` (6.1-D3),
//! runs are `runs` (6.2-A). The probes of the protections and the images'
//! check pods are in `protect`, `probes` and `images`: until `establish`
//! has run every protection but `survives_hub_restart` is `Pending`. A
//! pending protection does not stop a start (the set of backends refuses
//! one that is missing or partial, and lets a pending one through), so
//! the kind refuses content itself: `start` on a cluster is refused
//! (`not_established`) while a protection of the instances' column is not
//! established.

use super::client::ApiClient;
use super::cluster::KubeCluster;
use super::pod::{Content, Mount, PodKind, Settings};
use crate::backend::{
    Backend, BoxFuture, BoxStream, Capabilities, Capacity, Check, DeadlineSet, EnvironmentRef,
    EnvironmentSpec, Environments, FileWork, FoundImage, HubSocketPlace, ImageUse, InstanceRef,
    LastEstablished, ListedInstance, ListenMode, Location, LogSink, Output, ProbeResult,
    ReplaceCheck, RunRef, Status, Storage,
};
use crate::env::{ResolveRequest, Resolved};
use crate::error::{mark_not_started, mark_start_no_crash, unsupported_here};
use crate::logs::LogStream;
use crate::remote::authority::HubCredentials;
use crate::remote::cluster::{Cluster, Expected, ExpectedMount, PodPlan, PodShape};
use crate::remote::hub_socket::{HubSocketEntry, HubSocketRelays, relayed_units};
pub use crate::remote::machine::without_volume_paths;
use crate::remote::machine::{Remote, RemoteConfig, reason, reason_of};
use crate::remote::records::{Holders, RemoteRecords};
use crate::set::Records;
use openseat_types::config::ImageConfig;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::ProbeCheck;
use openseat_types::id::{BuildId, InstanceId, SpaceId};
use openseat_types::paths::Layout;
use openseat_types::plan::{EnvironmentPlan, PlanStep};
use openseat_types::remote::RemoteState;
use openseat_types::settings::Network;
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::collections::BTreeMap;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The kind's name in its declarations.
pub const KIND: &str = "kubernetes";

/// The mode of a directory the Hub makes on the volume (C55): the owner
/// and the volume's group, and new files take the group.
pub const DIR_MODE: u32 = 0o2770;

/// No capabilities at all, as `/proc/self/status` writes them.
pub(crate) const NO_CAPABILITIES: &str = "0000000000000000";

/// What a real cluster needs beside the machine.
pub struct OnCluster {
    pub cluster: Arc<KubeCluster>,
    /// The Hub's records of backends: a space's user id is kept there
    /// (the store's `container_uids`, C18).
    pub records: Arc<dyn Records>,
    pub space_uids: (u32, u32),
    /// `build_uids` (C18): the ids of builds, and of the probe pods.
    pub build_uids: (u32, u32),
    /// `[[images]]`: a spec names its image by one of these.
    pub images: Vec<ImageConfig>,
    /// The user the Hub runs as: the owner of every directory it makes.
    pub hub_uid: u32,
}

enum Mode {
    Cluster(OnCluster),
    /// The pods are processes of this host (the tests' cluster). Builds,
    /// spaces' directories and runs are done as the `process` kind does
    /// them, in place of the pods of later pieces.
    #[cfg(feature = "host-pod")]
    HostPods(Box<crate::process::ProcessBackend>),
}

/// A backend of the `kubernetes` kind.
pub struct KubernetesBackend {
    remote: Remote,
    layout: Layout,
    mode: Mode,
    /// `openseat-hub check` looks and removes nothing (S4 C134(4)).
    observe: bool,
    /// The units given a relayed Hub socket, each served (piece 6.2-B).
    relays: HubSocketRelays,
    /// The cluster's version, once it was read.
    version: Mutex<Option<String>>,
    /// Builds and the work on the volume (piece 6.1-D3).
    work: super::tasks::Work,
    /// The protections and the images (piece 6.1-D2). `None` over the
    /// tests' host pods unless a test gives one ([`Self::examined_by`]).
    examiner: Option<super::protect::Examiner>,
    /// Whether the pods' agents hold the moving deadline (piece 6.3-B).
    holding: super::deadline::Holding,
}

impl std::fmt::Debug for KubernetesBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KubernetesBackend").finish_non_exhaustive()
    }
}

/// Where an instance's log directory is on the volume: the agent's
/// container mounts it, and the log is the one file in it.
pub fn log_dir(layout: &Layout, id: &InstanceId) -> PathBuf {
    layout.instance_logs().join(format!("{id}.log"))
}

/// A refusal of this kind with one of §6's reasons, made before anything
/// was made.
fn refusal(why: &str, detail: impl std::fmt::Display) -> Error {
    mark_not_started(Error::new(
        crate::remote::machine::reason_code(why),
        format!("{why}: {detail}"),
    ))
}

/// The architecture as the agent reports it, for the entry's
/// `architecture`.
pub(crate) fn reported_architecture(configured: &str) -> String {
    match configured {
        "amd64" => "x86_64".to_owned(),
        "arm64" => "aarch64".to_owned(),
        other => other.to_owned(),
    }
}

/// Why a directory of the volume is not mounted (C55), in two texts:
/// what an operator reads in the Hub's log, with the path and the ids,
/// and what may reach a user, which names neither.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotMade {
    /// For the Hub's log only.
    pub detail: String,
    /// For the refusal: no path of the Hub and no id of the host.
    pub said: &'static str,
}

/// A directory of the volume as a pod will mount it, looked at on the
/// Hub's own mount (C55). The Hub makes every directory before a pod
/// mounts it; one that is missing would be made by the node, as root, and
/// one of another owner or group was not made by the Hub. Either is
/// refused, and no pod is asked for.
///
/// `root` is the data directory, the operator's own; `path` lies beneath
/// it, where content writes. From `root` down every name is opened in the
/// directory before it and no link is followed, so that what is looked at
/// is the directory a pod's `subPath` would name and not what a link in
/// its place points to.
pub fn made_by_the_hub(
    root: &Path,
    path: &Path,
    hub_uid: u32,
    volume_group: u32,
) -> std::result::Result<ExpectedMount, NotMade> {
    use rustix::io::Errno;
    let shown = path.display();
    let not = |said: &'static str, detail: String| NotMade { detail, said };
    let names = path
        .strip_prefix(root)
        .ok()
        .filter(|rest| {
            rest.components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        })
        .filter(|rest| !rest.as_os_str().is_empty());
    let Some(names) = names else {
        return Err(not(
            "is not a directory of the volume",
            format!("{shown} is not beneath {}", root.display()),
        ));
    };
    let top = std::fs::File::open(root).map_err(|e| {
        not(
            "cannot be looked at",
            format!(
                "the data directory {} cannot be opened: {e}",
                root.display()
            ),
        )
    })?;
    let dir = crate::podman::transfer::open_dir_beneath_no_links(top.as_fd(), names).map_err(
        |e| match e {
            Errno::NOENT => not(
                "is not there: the Hub makes it before a pod mounts it",
                format!("the directory {shown} is not there"),
            ),
            Errno::NOTDIR | Errno::LOOP => not(
                "is not a directory, or a link is on the way to it",
                format!("{shown} is not a directory, or a link is on the way to it"),
            ),
            e => not(
                "cannot be looked at",
                format!("the directory {shown} cannot be looked at: {e}"),
            ),
        },
    )?;
    let stat = rustix::fs::fstat(&dir).map_err(|e| {
        not(
            "cannot be looked at",
            format!("the directory {shown} cannot be looked at: {e}"),
        )
    })?;
    if stat.st_uid != hub_uid || stat.st_gid != volume_group {
        return Err(not(
            "has another owner or group than the Hub gives its directories: the Hub did not \
             make it",
            format!(
                "the directory {shown} belongs to {}:{} and not to {hub_uid}:{volume_group}",
                stat.st_uid, stat.st_gid
            ),
        ));
    }
    let Some(path) = path.to_str() else {
        return Err(not(
            "has a name a pod cannot use",
            format!("{shown} is not a path a pod can name"),
        ));
    };
    Ok(ExpectedMount {
        path: path.to_owned(),
        owner_uid: stat.st_uid,
        owner_gid: stat.st_gid,
        mode: stat.st_mode & 0o7777,
    })
}

/// Makes the directory of an instance's log as the Hub makes every
/// directory of the volume: its own, the volume's group, mode `2770`.
fn make_log_dir(dir: &Path, volume_group: u32) -> std::io::Result<()> {
    match std::fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e),
    }
    std::os::unix::fs::chown(dir, None, Some(volume_group))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(DIR_MODE))
}

/// The names of a path under the data directory, if it lies there.
fn names_under<'a>(layout: &Layout, path: &'a Path) -> Option<Vec<&'a str>> {
    path.strip_prefix(layout.data_dir())
        .ok()?
        .components()
        .map(|c| match c {
            std::path::Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect()
}

impl OnCluster {
    /// The registry reference of the image a spec names, by a configured
    /// image's name or reference. Only the operator's images run (C3): a
    /// reference that `[[images]]` does not hold is refused, also one by
    /// digest.
    fn image_of(&self, spec: &InstanceSpec) -> std::result::Result<String, String> {
        let Some(named) = spec.image.as_deref().filter(|i| !i.is_empty()) else {
            return Err("the instance names no image, and a pod runs in one".to_owned());
        };
        if let Some(image) = self
            .images
            .iter()
            .find(|i| i.name == named || i.reference == named)
        {
            return Ok(image.reference.clone());
        }
        Err(format!("`{named}` is none of the configured images"))
    }

    /// The directories of the volume an instance mounts (§5), from the
    /// paths of its spec, which are the same in the pod as in the Hub.
    fn mounts_of(
        &self,
        layout: &Layout,
        spec: &InstanceSpec,
    ) -> std::result::Result<Vec<Mount>, String> {
        let id = spec.instance_id.as_str();
        let own = spec.space_id.to_string();
        let outside = |what: &str, path: &Path| {
            format!(
                "{what} {} is not where the volume has such a directory",
                path.display()
            )
        };
        // A pod mounts its own space's directories and no other's: what
        // keeps spaces apart on the volume is the mounts (C20).
        let foreign = |what: &str, path: &Path| {
            format!(
                "{what} {} is another space's and not a directory of the space {own}",
                path.display()
            )
        };
        let mut mounts = Vec::new();
        match names_under(layout, &spec.bundle_path).as_deref() {
            Some(["bundles", space, _]) if *space != own => {
                return Err(foreign("the bundle", &spec.bundle_path));
            }
            Some(["bundles", space, bundle]) => {
                mounts.push(Mount::bundle(space, bundle, &spec.bundle_path));
            }
            _ => return Err(outside("the bundle", &spec.bundle_path)),
        }
        if !spec.env_path.as_os_str().is_empty() {
            match names_under(layout, &spec.env_path).as_deref() {
                Some(["envs", key]) => mounts.push(Mount::environment(key, &spec.env_path)),
                _ => return Err(outside("the environment", &spec.env_path)),
            }
        }
        match names_under(layout, &spec.space_data_path).as_deref() {
            Some(["spaces", space, "data"]) if *space != own => {
                return Err(foreign("the space's data", &spec.space_data_path));
            }
            Some(["spaces", space, "data"]) => {
                mounts.push(Mount::space_data(space, &spec.space_data_path));
            }
            _ => return Err(outside("the space's data", &spec.space_data_path)),
        }
        mounts.push(Mount::instance_log(id, &log_dir(layout, &spec.instance_id)));
        Ok(mounts)
    }

    /// The pod of an instance: what the machine is given to record and to
    /// ask the cluster for. Every refusal here is made before anything.
    async fn plan(&self, layout: &Layout, spec: &InstanceSpec) -> Result<PodPlan> {
        let settings = self.cluster.settings();
        let id = &spec.instance_id;
        // What reaches a user names no path of the Hub and no id of the
        // host; the whole of it is in the Hub's log (C39).
        let mismatch = |said: String, detail: &str| {
            tracing::warn!(
                instance = %id,
                space = %spec.space_id,
                "the start is refused as {}: {detail}",
                reason::VOLUME_MISMATCH
            );
            refusal(reason::VOLUME_MISMATCH, said)
        };
        let image = self
            .image_of(spec)
            .map_err(|why| refusal(reason::IMAGE_MISSING, why))?;
        let mounts = self.mounts_of(layout, spec).map_err(|why| {
            mismatch(
                "a directory of the instance is not where the volume has such a directory, \
                 or is another space's"
                    .to_owned(),
                &why,
            )
        })?;
        // C55: every directory the pod mounts is the Hub's own making, or
        // the pod is not asked for; and the agent must report each as it
        // is here. Looked at before anything is made or taken for the
        // instance: a start that is refused here leaves no user id held
        // and no directory behind.
        let made = |mount: &Mount| {
            made_by_the_hub(
                layout.data_dir(),
                mount.path(),
                self.hub_uid,
                settings.volume_group,
            )
            .map_err(|not| {
                mismatch(
                    format!(
                        "the directory `{}` of the volume {}",
                        mount.sub_path(),
                        not.said
                    ),
                    &not.detail,
                )
            })
        };
        let logs = log_dir(layout, id);
        let mut expected = Vec::with_capacity(mounts.len());
        for mount in mounts.iter().filter(|m| m.path() != logs) {
            expected.push(made(mount)?);
        }
        let (first, last) = self.space_uids;
        let uid = self
            .records
            .allocate_container_uid(spec.space_id, first, last)
            .await
            .map_err(mark_not_started)?
            .ok_or_else(|| {
                mark_not_started(Error::new(
                    ErrorCode::BackendUidsExhausted,
                    format!("every user id of {first}-{last} is held by a space"),
                ))
            })?;
        // The one directory the Hub makes here, last, and looks at as at
        // the others.
        make_log_dir(&logs, settings.volume_group).map_err(|e| {
            mismatch(
                "the directory of the instance's log cannot be made".to_owned(),
                &format!("{} cannot be made: {e}", logs.display()),
            )
        })?;
        for mount in mounts.iter().filter(|m| m.path() == logs) {
            expected.push(made(mount)?);
        }
        let profile = settings.apparmor_profile.as_str();
        let content = Content {
            kind: PodKind::Service,
            space: spec.space_id.to_string(),
            version: spec.version_id.to_string(),
            network_open: spec.network == Network::Allow,
            spec_hash: spec.metadata.spec_hash.clone(),
            image,
            memory_bytes: spec.limits.memory.as_bytes(),
            // Rounded up to a whole thousandth of a CPU, and never none.
            cpu_millis: ((spec.limits.cpu * 1000.0).ceil() as u64).max(1),
            mounts,
            proxy_port: None,
            active_deadline_seconds: None,
        };
        Ok(PodPlan {
            name: String::new(),
            instance_id: id.to_string(),
            labels: BTreeMap::new(),
            nonce: String::new(),
            installation: String::new(),
            authorities: Vec::new(),
            uid,
            command: spec.command.clone(),
            workdir: spec.workdir.clone(),
            app_socket: layout.instance_socket(id),
            hub_socket: None,
            run_dir: layout.instance_run_dir(id),
            log_dir: logs,
            // The cluster compares the object that was sent (C28); this
            // short form is for a cluster without objects.
            shape: PodShape {
                containers: Vec::new(),
                volumes: Vec::new(),
                uid,
                fixed: BTreeMap::new(),
            },
            expected: Expected {
                uid: Some(uid),
                gid: Some(settings.volume_group),
                architecture: Some(reported_architecture(&settings.architecture)),
                readonly_root: Some(true),
                no_new_privs: Some(true),
                cap_eff: Some(NO_CAPABILITIES.to_owned()),
                // The runtime's default profile has the runtime's name
                // for it, which the probes record: `start` sets what a
                // pod must report (C49 (5)), and its image's id (C58).
                apparmor: (profile != super::pod::RUNTIME_DEFAULT).then(|| profile.to_owned()),
                mounts: Some(expected),
                ..Expected::default()
            },
            content: Some(Arc::new(content)),
        })
    }
}

impl KubernetesBackend {
    /// The kind on a cluster. `cfg` is the machine's, with the backend's
    /// name and the Hub's identity; under `observe` nothing is swept.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        layout: Layout,
        on: OnCluster,
        records: Arc<dyn RemoteRecords>,
        holders: Arc<dyn Holders>,
        creds: HubCredentials,
        mut cfg: RemoteConfig,
        observe: bool,
    ) -> Self {
        // Pods with the Hub's labels and no row are this kind's to delete,
        // behind the gate of C35.
        cfg.sweep_orphans = !observe;
        cfg.volume_root = Some(layout.data_dir().to_owned());
        let for_logs = layout.clone();
        let cluster: Arc<dyn Cluster> = on.cluster.clone();
        let examiner_cfg = cfg.clone();
        let remote = Remote::new(
            cfg,
            cluster,
            records,
            holders.clone(),
            creds.clone(),
            move |id| log_dir(&for_logs, id).join(openseat_agent::logs::LOG_NAME),
        );
        // The probe and check pods are made and deleted through the machine's
        // cluster, which stands down with it (C96 (2)): every create and
        // delete on this backend is covered, not only an instance's.
        let examiner = super::protect::Examiner::on_cluster(
            &on,
            remote.cluster().clone(),
            &layout,
            &creds,
            &examiner_cfg,
        );
        // One store of the claims of `build_uids` for builds and checks.
        let mut work = super::tasks::Work::new(
            crate::env::BuildSettings::default(),
            crate::env::BuildSlots::new(1),
            on.build_uids,
        );
        work.adopt_claims(examiner.claims().clone());
        // The examiner's checks take claims too: they follow this
        // member's hold from the start (piece 6.1-G).
        examiner.claims().fence_by(holders.clone());
        // A Hub's claims make their lock's file; `check`'s never do.
        if !observe {
            examiner.claims().keeps_lock();
        }
        Self {
            relays: HubSocketRelays::new(remote.streams()),
            remote,
            layout,
            mode: Mode::Cluster(on),
            observe,
            version: Mutex::default(),
            work,
            examiner: Some(examiner),
            holding: super::deadline::Holding::default(),
        }
    }

    /// The same backend with what its builds are made with: the Hub's
    /// settings of builds, its build slots, the entry's `build_uids` and
    /// the sizes of a build's pod (piece 6.1-D3). Where the backend has
    /// an examiner, the claims of `build_uids` are the examiner's: one
    /// store for builds, probe pods and check pods (C18).
    #[must_use]
    pub fn with_builds(mut self, mut work: super::tasks::Work) -> Self {
        if let Some(examiner) = &self.examiner {
            work.adopt_claims(examiner.claims().clone());
            examiner.claims().fence_by(self.remote.holders().clone());
            if !self.observe {
                examiner.claims().keeps_lock();
            }
        }
        self.work = work;
        self
    }

    /// What builds and the work on the volume keep (piece 6.1-D3).
    pub fn work(&self) -> &super::tasks::Work {
        &self.work
    }

    /// What a pod that is not an instance needs of this backend.
    pub(super) fn tasks(&self) -> super::tasks::Ctx<'_> {
        super::tasks::Ctx {
            remote: &self.remote,
            layout: &self.layout,
            work: &self.work,
            on: match &self.mode {
                Mode::Cluster(on) => Some(on),
                #[cfg(feature = "host-pod")]
                Mode::HostPods(_) => None,
            },
            examiner: self.examiner.as_ref(),
            relays: Some(&self.relays),
            holding: &self.holding,
        }
    }

    /// For the tests: the agent of `instance`'s pod answered a
    /// confirmation with `answer`, taken as the kind takes such an answer.
    #[cfg(feature = "host-pod")]
    #[doc(hidden)]
    pub async fn agent_answered(
        &self,
        instance: &InstanceId,
        answer: crate::remote::link::Msg,
    ) -> Result<DeadlineSet> {
        let held = self.remote.hold(instance).await?;
        self.tasks().judge(&held, &answer)
    }

    /// The kind over the tests' cluster of host processes: the machine,
    /// the answers and the sweep are this kind's own; a pod is planned as
    /// the host-pod kind plans it.
    #[cfg(feature = "host-pod")]
    pub fn over_host_pods(
        layout: Layout,
        builds: crate::env::BuildSettings,
        cluster: Arc<crate::host_pod::HostPodCluster>,
        records: Arc<dyn RemoteRecords>,
        holders: Arc<dyn Holders>,
        creds: HubCredentials,
        mut cfg: RemoteConfig,
    ) -> Self {
        cfg.sweep_orphans = true;
        cfg.volume_root = Some(layout.data_dir().to_owned());
        let for_logs = layout.clone();
        let mut work = super::tasks::Work::new(
            builds.clone(),
            crate::env::BuildSlots::for_settings(&builds),
            (0, 0),
        );
        work.host_agent = Some(cluster.agent_program().to_path_buf());
        let remote = Remote::new(cfg, cluster, records, holders, creds, move |id| {
            crate::host_pod::log_dir(&for_logs, id).join(openseat_agent::logs::LOG_NAME)
        });
        Self {
            work,
            relays: HubSocketRelays::new(remote.streams()),
            remote,
            mode: Mode::HostPods(Box::new(crate::process::ProcessBackend::new(
                layout.clone(),
                builds,
            ))),
            layout,
            observe: false,
            version: Mutex::default(),
            examiner: None,
            holding: super::deadline::Holding::default(),
        }
    }

    /// The same backend of a cluster, examined through `facts` and
    /// `probes` in the place of the cluster's own: for a test of `check`
    /// (`RemoteParts::examine`). The claims of `build_uids` are kept
    /// where the cluster's examiner keeps them.
    #[must_use]
    pub fn examined_with(
        mut self,
        facts: Arc<dyn super::protect::Facts>,
        probes: Arc<dyn super::probes::PodProbes>,
    ) -> Self {
        let on = match &self.mode {
            Mode::Cluster(on) => on,
            #[cfg(feature = "host-pod")]
            Mode::HostPods(_) => return self,
        };
        let examiner = super::protect::Examiner::new(
            facts,
            probes,
            on.cluster.settings(),
            on.space_uids,
            Arc::new(super::uids::UidClaims::new(
                self.layout.data_dir().join(super::build::RECORDS_DIR),
                on.build_uids,
            )),
            on.images.clone(),
        );
        self.work.adopt_claims(examiner.claims().clone());
        examiner.claims().fence_by(self.remote.holders().clone());
        if !self.observe {
            examiner.claims().keeps_lock();
        }
        self.examiner = Some(examiner);
        self
    }

    /// The same kind with protections and images that are established as
    /// on a cluster, by the examiner a test gives.
    #[cfg(feature = "host-pod")]
    #[must_use]
    pub fn examined_by(mut self, examiner: super::protect::Examiner) -> Self {
        self.work.adopt_claims(examiner.claims().clone());
        examiner.claims().fence_by(self.remote.holders().clone());
        if !self.observe {
            examiner.claims().keeps_lock();
        }
        self.examiner = Some(examiner);
        self
    }

    /// The protections and the images of this backend, where they are
    /// established.
    pub fn examiner(&self) -> Option<&super::protect::Examiner> {
        self.examiner.as_ref()
    }

    pub fn remote(&self) -> &Remote {
        &self.remote
    }

    /// The units of this backend with a relayed Hub socket.
    pub fn hub_socket_relays(&self) -> &HubSocketRelays {
        &self.relays
    }

    /// The same backend, whose units' Hub sockets are served by `entry`:
    /// the Hub's server, given once the Hub has made it (piece 6.2-B).
    #[must_use]
    pub fn with_hub_sockets(mut self, entry: HubSocketEntry) -> Self {
        self.relays.serve_with(entry);
        self
    }

    /// The stand-in for what later pieces build as pods, where the pods
    /// are host processes: never on a cluster.
    fn stand_in(&self) -> Option<&crate::process::ProcessBackend> {
        match &self.mode {
            Mode::Cluster(_) => None,
            #[cfg(feature = "host-pod")]
            Mode::HostPods(inner) => Some(inner),
        }
    }

    /// The pod this kind plans for an instance: what `start` gives the
    /// machine.
    pub async fn pod_plan(&self, spec: &InstanceSpec) -> Result<PodPlan> {
        match &self.mode {
            Mode::Cluster(on) => on.plan(&self.layout, spec).await,
            #[cfg(feature = "host-pod")]
            Mode::HostPods(_) => Ok(crate::host_pod::pod_plan(&self.layout, spec)),
        }
    }

    /// `start` with the plan given: a test plans what the pod will not
    /// be. The Hub starts content through [`Backend::start`] only, which
    /// refuses it while the protections are not established.
    pub async fn start_planned(
        &self,
        mut spec: InstanceSpec,
        mut plan: PodPlan,
    ) -> Result<InstanceRef> {
        // The Hub socket, where the unit was given a relayed place (C22).
        self.relays.give(&mut spec, &mut plan);
        let id = spec.instance_id.clone();
        let mounted = super::tasks::mounted_paths(&plan);
        match self.remote.start(&spec, plan).await {
            Ok(()) => {
                self.relays.begin(&id);
                Ok(InstanceRef::new(id))
            }
            Err(error) => {
                // C55: a directory the node made for a pod that is now
                // deleted.
                if reason_of(error.code) == Some(reason::VOLUME_MISMATCH) {
                    self.tasks().remove_strays(&mounted).await;
                }
                Err(self.start_error(&id, error).await)
            }
        }
    }

    /// What a failed start answers (§6, "Reasons a pod does not start").
    /// Two things are said of it, and apart. Whether it counts as a crash
    /// of the application is the reason's own ([`reason::counts_as_crash`]):
    /// a listener the application opened and an exit at start do, and no
    /// reason of the cluster, the node or the Hub does, whether or not
    /// its row is closed yet. Whether a pod may be left is the row's: a
    /// row that is closed, or was never written, has none, and the start
    /// is answered as not made; any other may have one, and the answer
    /// says so, so that the instance is stopped and no crash is counted.
    async fn start_error(&self, id: &InstanceId, mut error: Error) -> Error {
        error.message = without_volume_paths(&error.message, self.layout.data_dir());
        // A crash is said by a reason that counts as one, or is the
        // instance's own exit at its start. Anything else (a reason of
        // the cluster, a database that failed, a stop beside the start)
        // is no crash of the application, and the row says the rest.
        let crash = error.code == ErrorCode::InstanceExitedAtStart
            || reason_of(error.code).is_some_and(reason::counts_as_crash);
        if crash {
            return error;
        }
        match self.remote.records().get(id).await {
            Ok(None) => mark_not_started(error),
            Ok(Some(row)) if row.state == RemoteState::Closed => mark_not_started(error),
            _ => mark_start_no_crash(error),
        }
    }

    /// Why this backend starts no content now, if it does not (C13, C19).
    /// A protection that is `Pending` is not refused by the set of
    /// backends, which lets a start through while a probe is under way;
    /// here, before `establish` has run, nothing has probed at all, and
    /// content would run on a cluster nobody examined. So the kind refuses
    /// by itself while a protection of the instances' column is not
    /// established; the tests' host pods without an examiner run no
    /// content of anyone and are not refused.
    fn not_established(&self) -> Option<Error> {
        // Established by piece 6.1-D2's probes: what is missing, pending
        // or stopped by the AppArmor profile is said there.
        self.examiner.as_ref()?.protect.refusal()
    }

    /// The declarations of §1: what the probes established, and until
    /// they have run nothing but what follows from the rows.
    fn declared(&self) -> Capabilities {
        // What the probes established (piece 6.1-D2); over the tests' host
        // pods without an examiner nothing probes, and nothing but what
        // follows from the rows is established.
        let protections = match &self.examiner {
            Some(examiner) => examiner.protect.protections(),
            None => super::protect::all_pending(
                "the tests' host pods are not probed for their protections",
            ),
        };
        // The platform is the image: the ids the check pods reported.
        let platforms = match &self.examiner {
            Some(examiner) => examiner.images.ids(),
            None => Vec::new(),
        };
        // C50, §2 "Sizes": the agent's container is in every pod, and its
        // memory counts in `max_memory`.
        let instance_memory = match &self.mode {
            Mode::Cluster(_) => super::pod::AGENT_MEMORY_BYTES,
            #[cfg(feature = "host-pod")]
            Mode::HostPods(_) => 0,
        };
        Capabilities {
            kind: KIND.to_owned(),
            protections,
            listen_modes: vec![ListenMode::Tcp],
            warning: None,
            // C20: ownership on the volume is a fact, not a protection.
            // C47: and what the probes of the network did not show.
            note: Some(
                [
                    Some(
                        "every space's files on the shared volume belong to the Hub's user \
                         and the volume's group; what keeps spaces apart is that a pod \
                         mounts only its own directories"
                            .to_owned(),
                    ),
                    self.examiner.as_ref().and_then(|e| e.protect.note()),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("; "),
            ),
            location: Location::Remote,
            storage: Storage::Volume,
            output: Output::File,
            file_work: FileWork::Workload,
            capacity: Capacity::Own,
            // The agent of each pod holds it on its own clock (C36,
            // piece 6.3-B). A pod whose agent is older than the Hub holds
            // none; only it is without one (`arms_new_instances`).
            moving_deadline: true,
            platforms,
            instance_memory,
            testing_only: false,
        }
    }

    /// With the fence at the API on, every pod the probes and the checks
    /// make carries this process's epoch (a command takes the floor or its
    /// clock, and raises nothing): it is computed before any of them. One
    /// that cannot be computed now leaves them to be refused for it, and
    /// the next call tries again.
    async fn ensure_epoch(&self) {
        if self.remote.cluster().fence_on()
            && let Err(e) = self.remote.epoch().await
        {
            tracing::warn!("the epoch of this Hub cannot be computed yet: {e}");
        }
    }

    fn client(&self) -> Option<&Arc<ApiClient>> {
        match &self.mode {
            Mode::Cluster(on) => Some(on.cluster.client()),
            #[cfg(feature = "host-pod")]
            Mode::HostPods(_) => None,
        }
    }
}

impl Backend for KubernetesBackend {
    fn capabilities(&self) -> Capabilities {
        self.declared()
    }
    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        // A build runs what a lockfile names: content, as an instance
        // is, and refused while the protections are not established.
        if let Some(refused) = self.not_established() {
            return Err(refused);
        }
        self.tasks().prepare_env(spec, log).await
    }
    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        crate::error::refuse_volumes(&spec.volumes, "kubernetes")?;
        if let Some(refused) = self.not_established() {
            return Err(refused);
        }
        let plan = match &self.examiner {
            Some(examiner) => examiner.plan_examined(self, &spec).await?,
            None => self.pod_plan(&spec).await?,
        };
        self.start_planned(spec, plan).await
    }
    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        self.remote.stop(&instance.instance_id, grace).await
    }
    async fn list(&self) -> Result<Vec<ListedInstance>> {
        self.remote.list().await
    }
    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        self.remote.status(&instance.instance_id).await
    }
    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        self.remote.probe(&instance.instance_id, check).await
    }
    async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
        self.remote.connect(&instance.instance_id).await
    }
    async fn logs(&self, instance: &InstanceRef, from: u64, follow: bool) -> Result<LogStream> {
        // C29: the log is opened again for each look, and no link at
        // its place is followed.
        let file = self.remote.log_place(&instance.instance_id).await?;
        self.tasks().read_log(&file, from, follow)
    }
    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        self.tasks().prepare_space(space).await
    }
    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        self.tasks().remove_space(space).await
    }
    async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        crate::error::refuse_volumes(&spec.volumes, "kubernetes")?;
        // A run runs content, as an instance does, and is refused while
        // the protections are not established.
        if let Some(refused) = self.not_established() {
            return Err(refused);
        }
        self.tasks().start_run(spec).await
    }
    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        self.tasks().run_status(run).await
    }
    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        self.tasks().run_was_started(run).await
    }
    fn start_record_lasts(&self) -> bool {
        // The row lasts: it is written before the pod is asked for, and
        // kept until the closed rows are deleted.
        true
    }
    fn runtime_refusal(&self) -> Option<String> {
        None
    }
    async fn retry_runtime(&self) -> Result<()> {
        Ok(())
    }
    fn runtime_test(&self) -> bool {
        false
    }
    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        self.tasks().stop_run(run, grace).await
    }
    async fn move_run_deadline(
        &self,
        run: &RunRef,
        deadline: Duration,
        _grace: Duration,
    ) -> Result<DeadlineSet> {
        self.tasks().move_run_deadline(run, deadline).await
    }
    async fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
        _grace: Duration,
    ) -> Result<DeadlineSet> {
        self.tasks()
            .move_instance_deadline(instance, deadline)
            .await
    }
    fn arms_new_instances(&self) -> bool {
        self.holding.arms_new()
    }
    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        self.tasks().finish_run(run, keep_output).await
    }
    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        self.relays.close(&run.instance_id);
        self.tasks().remove_run(run).await
    }
    async fn hub_socket_dir(
        &self,
        _space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        self.relays.open(instance);
        // An adopted instance's row is held already (the listing took it),
        // and its streams are served from now on; a run's are once what
        // takes the run up took its row; a start's once the start
        // returned.
        if self.remote.holds(instance).await? {
            self.relays.begin(instance);
        }
        Ok(HubSocketPlace::Relayed)
    }
    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        self.relays.close(instance);
        Ok(())
    }
    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        relayed_units(&self.relays, &self.remote).await
    }
    // C39: no move, in either direction. Every backend of the kind uses
    // the one shared volume, so nothing would be moved.
    async fn space_data_empty(&self, _space: SpaceId) -> Result<bool> {
        Err(crate::error::unsupported("space_data_empty"))
    }
    async fn hand_over_space(&self, _space: SpaceId) -> Result<()> {
        Err(crate::error::unsupported("hand_over_space"))
    }
    async fn take_space(&self, _space: SpaceId) -> Result<PathBuf> {
        Err(crate::error::unsupported("take_space"))
    }
    async fn space_data_size(&self, _space: SpaceId) -> Result<Option<u64>> {
        Err(crate::error::unsupported("space_data_size"))
    }
    async fn room_for_move(&self, _bytes: u64) -> Result<()> {
        Err(crate::error::unsupported("room_for_move"))
    }
    fn move_refusal(&self, _asked: &str, _space: SpaceId, mut error: Error) -> Error {
        error.message = without_volume_paths(&error.message, self.layout.data_dir());
        error
    }
    async fn establish(&self) -> Result<Capabilities> {
        // The fence at the API (6.4-J, C96 (3)): every pod the probes make
        // carries this process's epoch, so it is computed first. A cluster
        // that cannot say the floor now leaves the probes to be refused
        // for it, and the next establishment tries again.
        self.ensure_epoch().await;
        if let Some(examiner) = &self.examiner {
            // C46: the admission rules always, the probe pods unless a
            // record was taken.
            let held = examiner.held_build_uids(&self.remote).await;
            examiner.protect.establish(&held).await;
        } else if let Some(client) = self.client() {
            // The version is for the record only: a cluster that does not
            // answer now is asked again at the next establishment.
            if let Ok(version) = client.version().await {
                *self.version.lock().unwrap_or_else(|e| e.into_inner()) = Some(version);
            }
        }
        Ok(self.declared())
    }
    async fn housekeeping(&self) -> Result<()> {
        if self.observe {
            return Ok(());
        }
        // Every part is done in every round, whatever another answers:
        // the round answers the first error. The examiner's part runs
        // beside the part of the pods and the builds, which may wait for
        // minutes on what a build left: the probe of the admission rules
        // is not held up by it.
        let settled = self.remote.settle().await;
        let tasks = self.tasks();
        let examined = async {
            if let Some(examiner) = &self.examiner {
                // C46: the admission rules every five minutes, and the
                // check pods past their time.
                examiner.protect.housekeep().await;
            }
        };
        let (kept, ()) = tokio::join!(tasks.housekeeping(), examined);
        let inner = match self.stand_in() {
            Some(inner) => inner.housekeeping().await,
            None => Ok(()),
        };
        settled.and(kept).and(inner)
    }
    fn kind_version(&self) -> String {
        if let Some(examiner) = &self.examiner {
            return examiner.protect.kind_version();
        }
        let version = self.version.lock().unwrap_or_else(|e| e.into_inner());
        match version.as_deref() {
            Some(version) => format!("{KIND} {version}"),
            None => format!("{KIND} (the cluster's version was not read)"),
        }
    }
    async fn establish_needed(&self, last: Option<LastEstablished>) -> bool {
        self.ensure_epoch().await;
        match &self.examiner {
            Some(examiner) => {
                if last.is_none() && self.observe {
                    // `check`, which takes no record for this kind, examines
                    // the images again too.
                    examiner.images.forget();
                }
                let held = examiner.held_build_uids(&self.remote).await;
                examiner.protect.establish_needed(last, &held).await
            }
            None => true,
        }
    }
    fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        self.examiner.as_ref()?.protect.attempts()
    }
    async fn images(&self) -> Result<Vec<FoundImage>> {
        self.ensure_epoch().await;
        match &self.examiner {
            Some(examiner) => {
                let held = examiner.held_build_uids(&self.remote).await;
                Ok(examiner.images.examine(&held).await)
            }
            None => Ok(Vec::new()),
        }
    }
    async fn images_listed(&self) -> Result<Vec<FoundImage>> {
        match &self.examiner {
            Some(examiner) => Ok(examiner.images.listed()),
            None => Ok(Vec::new()),
        }
    }
    async fn unreadable_notes(&self) -> Vec<String> {
        // This kind keeps its notes in the database.
        Vec::new()
    }
    async fn check_report(&self) -> crate::backend::KindReport {
        self.ensure_epoch().await;
        let Some(examiner) = &self.examiner else {
            return crate::backend::KindReport::default();
        };
        let on = match &self.mode {
            Mode::Cluster(on) => Some(on),
            #[cfg(feature = "host-pod")]
            Mode::HostPods(_) => None,
        };
        let build_uids = examiner.claims().range();
        let entry = super::check::Entry {
            settings: on.map(|on| on.cluster.settings()),
            space_uids: on.map_or((0, 0), |on| on.space_uids),
            build_uids,
        };
        super::check::report(examiner, &entry).await
    }
}

impl Environments for KubernetesBackend {
    fn plan(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        crate::env::refuse_programs(plan, "kubernetes")?;
        if let Some(inner) = self.stand_in() {
            return inner.plan(plan, bundle_dir, space);
        }
        Err(unsupported_here(
            "a `kubernetes` backend plans an environment on an image: the deployment chooses one",
        ))
    }
    fn plan_with_steps(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        crate::env::refuse_programs(plan, "kubernetes")?;
        if let Some(inner) = self.stand_in() {
            return inner.plan_with_steps(plan, bundle_dir, space, steps, bundle);
        }
        Err(unsupported_here(
            "a `kubernetes` backend plans an environment on an image: the deployment chooses one",
        ))
    }
    fn plan_on_image(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[PlanStep],
        bundle: &str,
        image: &ImageUse,
    ) -> Result<EnvironmentSpec> {
        crate::env::refuse_programs(plan, "kubernetes")?;
        if let Some(inner) = self.stand_in() {
            return inner.plan_on_image(plan, bundle_dir, space, steps, bundle, image);
        }
        if !steps.is_empty() {
            return Err(super::build::steps_refused());
        }
        crate::env::plan_on_image(
            &self.layout,
            &self.work.builds,
            plan,
            bundle_dir,
            space,
            steps,
            bundle,
            image,
        )
    }
    // What the kind does not build is refused by `refused_on_image`.
    fn able_to_build(
        &self,
        _: &openseat_types::plan::EnvironmentPlan,
    ) -> crate::backend::BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn refused_on_image(&self, plan: &EnvironmentPlan, steps: &[PlanStep]) -> Result<()> {
        crate::env::refuse_programs(plan, "kubernetes")?;
        if self.stand_in().is_none() && !steps.is_empty() {
            return Err(super::build::steps_refused());
        }
        Ok(())
    }
    fn platform_changed(&self, key: &str) -> Option<bool> {
        // The platform is the image, whose id is in the key.
        self.tasks().env_finished(key).then_some(false)
    }
    fn remove(&self, key: &str, still_unused: Option<ReplaceCheck>) -> BoxFuture<'_, Result<()>> {
        let key = key.to_owned();
        Box::pin(async move { self.tasks().remove_env(&key, still_unused).await })
    }
    fn heal(&self, key: &str) -> BoxFuture<'_, Result<()>> {
        let key = key.to_owned();
        Box::pin(async move { self.tasks().heal_env(&key).await })
    }
    fn heal_bare(&self) -> BoxFuture<'_, Vec<(String, Error)>> {
        if let Some(inner) = self.stand_in() {
            return inner.heal_bare();
        }
        Box::pin(async { Vec::new() })
    }
    fn resolve(&self, request: ResolveRequest, log: LogSink) -> BoxFuture<'_, Result<Resolved>> {
        if let Some(inner) = self.stand_in() {
            return Environments::resolve(inner, request, log);
        }
        // A resolution needs a sandbox with the package file in it: a
        // build pod mounts an environment's tree and nothing else (§5).
        Box::pin(async { Err(crate::backend::cannot_resolve()) })
    }
    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
        if let Some(inner) = self.stand_in() {
            return Environments::discard_resolution(inner, id);
        }
        Box::pin(async { Ok(()) })
    }

    /// The Hub sees the volume a pod mounts: a tree that is not there now
    /// would be made by the node, empty.
    fn environment_missing(&self, path: &Path) -> BoxFuture<'_, std::io::Result<bool>> {
        if let Some(inner) = self.stand_in() {
            return Environments::environment_missing(inner, path);
        }
        crate::backend::no_tree_at(path)
    }
}

/// The settings of an entry for the cluster: the group of the volume is
/// the group of the data directory on the Hub's own mount, and the base
/// definition is read from `pod_template_file`.
pub fn settings_of(
    entry: &openseat_types::config::BackendConfig,
    layout: &Layout,
) -> std::result::Result<Settings, String> {
    let data = layout.data_dir();
    let volume_group = std::fs::metadata(data)
        .map_err(|e| {
            format!(
                "the data directory {} cannot be looked at for the volume's group: {e}",
                data.display()
            )
        })?
        .gid();
    let base = match &entry.pod_template_file {
        Some(path) => Some(read_base(path)?),
        None => None,
    };
    Settings::from_config(entry, volume_group, base).map_err(|e| e.0)
}

/// The base pod definition of `pod_template_file` (C16): one JSON object
/// of at most 64 KiB.
pub fn read_base(path: &Path) -> std::result::Result<serde_json::Value, String> {
    use std::io::Read;
    let shown = path.display();
    let most = openseat_types::config::KUBERNETES_POD_TEMPLATE_MAX;
    let file = std::fs::File::open(path)
        .map_err(|e| format!("`pod_template_file` {shown} cannot be read: {e}"))?;
    let mut text = Vec::new();
    file.take(most + 1)
        .read_to_end(&mut text)
        .map_err(|e| format!("`pod_template_file` {shown} cannot be read: {e}"))?;
    if text.len() as u64 > most {
        return Err(format!(
            "`pod_template_file` {shown} is larger than {most} bytes"
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&text).map_err(|e| {
        format!(
            "`pod_template_file` {shown} is not a pod definition written as JSON (which a \
             YAML reader also reads): {e}"
        )
    })?;
    if !value.is_object() {
        return Err(format!("`pod_template_file` {shown} is not one object"));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Established, Protection};

    #[test]
    fn a_volume_path_is_taken_out_of_a_message() {
        let data = Path::new("/srv/data");
        assert_eq!(
            without_volume_paths(
                "cannot remove `/srv/data/spaces/s1/data/x`: busy (/srv/data/y)",
                data
            ),
            "cannot remove `(a path of the volume)`: busy ((a path of the volume))"
        );
        assert_eq!(without_volume_paths("nothing here", data), "nothing here");
    }

    #[test]
    fn a_directory_the_hub_did_not_make_is_refused_and_its_own_is_expected_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("own");
        std::fs::create_dir(&own).unwrap();
        let meta = std::fs::metadata(&own).unwrap();
        let (uid, gid) = (meta.uid(), meta.gid());
        let root = dir.path();
        let expected = made_by_the_hub(root, &own, uid, gid).unwrap();
        assert_eq!(expected.path, own.to_str().unwrap());
        assert_eq!((expected.owner_uid, expected.owner_gid), (uid, gid));
        assert_eq!(expected.mode, meta.mode() & 0o7777);

        // Another owner, another group, a missing directory, a link. What
        // is said names no path and no id; the detail, for the log, does.
        let shown = root.to_str().unwrap();
        let clean = |not: &NotMade| {
            assert!(!not.said.contains(shown), "{}", not.said);
            assert!(!not.said.contains(&uid.to_string()), "{}", not.said);
            assert!(not.detail.contains(shown), "{}", not.detail);
        };
        let not = made_by_the_hub(root, &own, uid + 1, gid).unwrap_err();
        assert!(not.said.contains("the Hub did not make it"), "{not:?}");
        assert!(not.detail.contains(&format!("{uid}:{gid}")), "{not:?}");
        clean(&not);
        let not = made_by_the_hub(root, &own, uid, gid + 1).unwrap_err();
        assert!(not.said.contains("the Hub did not make it"), "{not:?}");
        clean(&not);
        let not = made_by_the_hub(root, &root.join("none"), uid, gid).unwrap_err();
        assert!(not.said.contains("is not there"), "{not:?}");
        clean(&not);
        let link = root.join("link");
        std::os::unix::fs::symlink(&own, &link).unwrap();
        let not = made_by_the_hub(root, &link, uid, gid).unwrap_err();
        assert!(not.said.contains("is not a directory"), "{not:?}");
        clean(&not);
        // A link on the way is not followed either: the directory beyond
        // it is the Hub's own, and is still not what a pod would mount.
        std::fs::create_dir(own.join("inner")).unwrap();
        let through = link.join("inner");
        assert!(std::fs::metadata(&through).unwrap().is_dir());
        let not = made_by_the_hub(root, &through, uid, gid).unwrap_err();
        assert!(not.said.contains("a link is on the way"), "{not:?}");
        assert_eq!(
            made_by_the_hub(root, &own.join("inner"), uid, gid)
                .unwrap()
                .path,
            own.join("inner").to_str().unwrap()
        );
        // And nothing outside the data directory is looked at.
        let not = made_by_the_hub(&own, root, uid, gid).unwrap_err();
        assert!(
            not.said.contains("not a directory of the volume"),
            "{not:?}"
        );
    }

    #[test]
    fn the_base_definition_is_one_json_object_of_at_most_64_kib() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pod.json");
        std::fs::write(&file, r#"{"metadata":{"labels":{"team":"a"}}}"#).unwrap();
        assert_eq!(read_base(&file).unwrap()["metadata"]["labels"]["team"], "a");
        std::fs::write(&file, "metadata:\n  labels: {}\n").unwrap();
        assert!(read_base(&file).unwrap_err().contains("written as JSON"));
        std::fs::write(&file, "[]").unwrap();
        assert!(read_base(&file).unwrap_err().contains("not one object"));
        std::fs::write(&file, vec![b' '; 64 * 1024 + 1]).unwrap();
        assert!(read_base(&file).unwrap_err().contains("larger than"));
        assert!(
            read_base(&dir.path().join("none"))
                .unwrap_err()
                .contains("cannot be read")
        );
    }

    const ENTRY: &str = "name = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
        namespace = \"content\"\nvolume_claim = \"data\"\n\
        agent_image = \"registry.example.com/openseat/agent@sha256:\
        0000000000000000000000000000000000000000000000000000000000000000\"\n\
        architecture = \"arm64\"\nmax_instances = 5\nmax_memory = \"4GiB\"";
    const IMAGE: &str = "registry.example.com/py@sha256:\
        1111111111111111111111111111111111111111111111111111111111111111";

    /// The kind on a cluster nobody asks, over a data directory of the
    /// test's own, and a spec whose directories the "Hub" has made.
    fn planned_on(dir: &Path) -> (KubernetesBackend, Arc<KubeCluster>, Layout, InstanceSpec) {
        use crate::remote::authority::{
            Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE,
        };
        let layout = Layout::new(dir.join("d"), dir.join("d/run"));
        std::fs::create_dir_all(layout.instance_logs()).unwrap();
        let entry: openseat_types::config::BackendConfig = toml::from_str(ENTRY).unwrap();
        let settings = settings_of(&entry, &layout).unwrap();
        let api = super::super::ApiConfig::plain("192.0.2.1", 1, "content");
        let cluster = Arc::new(KubeCluster::new(Arc::new(ApiClient::new(api)), settings));
        let mut spec = crate::conformance::test_spec(vec!["/bin/true".to_owned()], BTreeMap::new());
        let records = crate::set::MemoryRecords::new();
        records.add_space(spec.space_id);
        let bundle = layout.bundle(spec.space_id, openseat_types::id::BundleId::new());
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::create_dir_all(layout.space_data(spec.space_id)).unwrap();
        spec.workdir.clone_from(&bundle);
        spec.bundle_path = bundle;
        spec.env_path = PathBuf::new();
        spec.space_data_path = layout.space_data(spec.space_id);
        spec.image = Some("py".to_owned());
        let image: ImageConfig =
            toml::from_str(&format!("name = \"py\"\nreference = \"{IMAGE}\"")).unwrap();
        let key = AuthorityKey::generate("test authority").unwrap();
        let backend = KubernetesBackend::new(
            layout.clone(),
            OnCluster {
                cluster: cluster.clone(),
                records: Arc::new(records),
                space_uids: entry.kubernetes_space_uids(),
                build_uids: entry.kubernetes_build_uids(),
                images: vec![image],
                hub_uid: std::fs::metadata(layout.data_dir()).unwrap().uid(),
            },
            Arc::new(crate::remote::records::MemRecords::new()),
            Arc::new(crate::remote::records::OnlyMember),
            HubCredentials::new(
                Authorities::new(AuthoritySet::single(key)),
                "member-1",
                "inst",
                DEFAULT_CERT_LIFE,
            ),
            RemoteConfig::new("k8s", "inst", "member-1", "hub-0"),
            false,
        );
        (backend, cluster, layout, spec)
    }

    #[tokio::test]
    async fn an_instance_is_planned_as_a_pod_of_its_own_directories() {
        // The test's directory is a temporary one of its own, as in the
        // other tests, but not beneath `/tmp`: the builder of pods refuses
        // a plan that mounts a directory there, since every pod has `/tmp`
        // as a volume of its own (`pod::checked_mounts`), and the plan is
        // given to the builder below. `/var/tmp` is the other place a
        // host keeps for this.
        let Ok(dir) = tempfile::tempdir_in("/var/tmp") else {
            eprintln!(
                "skipped: no temporary directory can be made in /var/tmp, and a plan beneath \
                 /tmp is refused by the builder of pods"
            );
            return;
        };
        let (backend, cluster, layout, spec) = planned_on(dir.path());
        assert!(backend.remote().config().sweep_orphans, "this kind sweeps");
        let data = std::fs::metadata(layout.data_dir()).unwrap();
        let mut plan = backend.pod_plan(&spec).await.unwrap();
        let (first, last) = (100_000, 165_535);
        assert!((first..=last).contains(&plan.uid), "{}", plan.uid);
        // The same space has the same id at its next instance.
        assert_eq!(backend.pod_plan(&spec).await.unwrap().uid, plan.uid);
        let content = plan.content.clone().unwrap();
        assert_eq!(content.kind, PodKind::Service);
        assert_eq!(content.image, IMAGE);
        assert!(content.network_open);
        assert_eq!(content.cpu_millis, 1000);
        assert_eq!(content.memory_bytes, spec.limits.memory.as_bytes());
        // C50: the agent's memory is counted beside it, and is what the
        // pod asks the cluster for.
        let caps = backend.capabilities();
        assert_eq!(caps.instance_memory, 64 * 1024 * 1024);
        assert_eq!(
            super::super::quantity::milli(super::super::pod::AGENT_MEMORY),
            Some(i128::from(caps.instance_memory) * 1000)
        );
        let subs: Vec<&str> = content.mounts.iter().map(Mount::sub_path).collect();
        let logs = log_dir(&layout, &spec.instance_id);
        assert_eq!(
            subs,
            vec![
                format!(
                    "bundles/{}/{}",
                    spec.space_id,
                    spec.bundle_path.file_name().unwrap().to_str().unwrap()
                ),
                format!("spaces/{}/data", spec.space_id),
                format!("logs/instances/{}.log", spec.instance_id),
            ]
        );
        // The log's directory is made by the Hub, before the pod, as §5
        // says every directory is.
        let made = std::fs::metadata(&logs).unwrap();
        assert_eq!(made.mode() & 0o7777, DIR_MODE);
        assert_eq!((made.uid(), made.gid()), (data.uid(), data.gid()));
        // What the agent must report: the ids and the mounts as they are
        // on the Hub's own mount.
        let expected = &plan.expected;
        assert_eq!(expected.uid, Some(plan.uid));
        assert_eq!(expected.gid, Some(data.gid()));
        assert_eq!(expected.architecture.as_deref(), Some("aarch64"));
        assert_eq!(expected.readonly_root, Some(true));
        assert_eq!(expected.no_new_privs, Some(true));
        assert_eq!(expected.cap_eff.as_deref(), Some(NO_CAPABILITIES));
        assert_eq!(expected.apparmor.as_deref(), Some("openseat-content-1"));
        let mounts = expected.mounts.as_ref().unwrap();
        assert_eq!(mounts.len(), 3);
        for mount in mounts {
            assert_eq!((mount.owner_uid, mount.owner_gid), (data.uid(), data.gid()));
        }
        assert_eq!(mounts[2].path, logs.to_str().unwrap());
        assert_eq!(mounts[2].mode, DIR_MODE);
        // And the plan is a pod the cluster's builder accepts.
        plan.name = crate::remote::cluster::pod_name(spec.instance_id.as_str());
        plan.nonce = "0".repeat(32);
        plan.installation = "inst".to_owned();
        let pod = cluster.planned(&plan).unwrap();
        assert_eq!(pod["metadata"]["name"], plan.name.as_str());
    }

    #[tokio::test]
    async fn a_missing_directory_an_unknown_image_and_a_path_off_the_volume_refuse_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let (backend, _cluster, layout, spec) = planned_on(dir.path());
        let data_dir = layout.data_dir().display().to_string();
        let refused = |error: Error, code: ErrorCode, says: &str| {
            assert_eq!(error.code, code, "{error}");
            assert!(error.message.contains(says), "{error}");
            assert!(
                crate::error::refused_before_start(&error),
                "nothing was made: {error}"
            );
            // L7: no path of the Hub reaches whoever reads the refusal.
            assert!(!error.message.contains(&data_dir), "{error}");
        };
        let logs = log_dir(&layout, &spec.instance_id);
        // C55: the space's data is not there. A node would make it, as
        // root; the Hub asks for no pod.
        std::fs::remove_dir(layout.space_data(spec.space_id)).unwrap();
        refused(
            backend.pod_plan(&spec).await.unwrap_err(),
            ErrorCode::BackendVolumeMismatch,
            "is not there",
        );
        // The check came first: nothing was made for the instance, and no
        // user id is held for its space.
        assert!(!logs.exists(), "no log directory before the checks");
        let Mode::Cluster(on) = &backend.mode else {
            panic!("the kind is on a cluster");
        };
        assert_eq!(
            on.records
                .container_uids()
                .await
                .unwrap()
                .iter()
                .filter(|held| held.space == spec.space_id)
                .count(),
            0,
            "no user id before the checks"
        );
        std::fs::create_dir(layout.space_data(spec.space_id)).unwrap();
        // A directory of another owner was not made by the Hub. Only root
        // can make one in a test.
        if rustix::process::getuid().is_root() {
            let data = layout.space_data(spec.space_id);
            std::os::unix::fs::chown(&data, Some(4242), None).unwrap();
            let error = backend.pod_plan(&spec).await.unwrap_err();
            assert!(
                !error.message.contains("4242"),
                "no id of the host: {error}"
            );
            refused(
                error,
                ErrorCode::BackendVolumeMismatch,
                "the Hub did not make it",
            );
            std::os::unix::fs::chown(&data, Some(0), None).unwrap();
        } else {
            eprintln!(
                "skipped: the case of a directory owned by another user (root's among them) \
                 needs root to make such a directory; the test does not run as root"
            );
        }
        let mut elsewhere = spec.clone();
        elsewhere.space_data_path = dir.path().join("elsewhere");
        refused(
            backend.pod_plan(&elsewhere).await.unwrap_err(),
            ErrorCode::BackendVolumeMismatch,
            "is not where the volume has such a directory",
        );
        // L3: the directories of another space, made by the Hub as every
        // directory is, are not this instance's to mount.
        let other = SpaceId::new();
        let others_data = layout.space_data(other);
        std::fs::create_dir_all(&others_data).unwrap();
        let mut foreign = spec.clone();
        foreign.space_data_path = others_data;
        refused(
            backend.pod_plan(&foreign).await.unwrap_err(),
            ErrorCode::BackendVolumeMismatch,
            "another space's",
        );
        let others_bundle = layout.bundle(other, openseat_types::id::BundleId::new());
        std::fs::create_dir_all(&others_bundle).unwrap();
        let mut foreign = spec.clone();
        foreign.bundle_path = others_bundle;
        refused(
            backend.pod_plan(&foreign).await.unwrap_err(),
            ErrorCode::BackendVolumeMismatch,
            "another space's",
        );
        let mut unknown = spec.clone();
        unknown.image = Some("r".to_owned());
        refused(
            backend.pod_plan(&unknown).await.unwrap_err(),
            ErrorCode::BackendImageMissing,
            "none of the configured images",
        );
        // L4: a reference by digest that `[[images]]` does not hold is
        // not the operator's image.
        let mut unlisted = spec.clone();
        unlisted.image = Some(IMAGE.replace("/py@", "/other@"));
        refused(
            backend.pod_plan(&unlisted).await.unwrap_err(),
            ErrorCode::BackendImageMissing,
            "none of the configured images",
        );
        // The configured one is named by its name or by its reference.
        let mut by_reference = spec.clone();
        by_reference.image = Some(IMAGE.to_owned());
        let plan = backend.pod_plan(&by_reference).await.unwrap();
        assert_eq!(plan.content.unwrap().image, IMAGE);
        let mut none = spec.clone();
        none.image = None;
        refused(
            backend.pod_plan(&none).await.unwrap_err(),
            ErrorCode::BackendImageMissing,
            "names no image",
        );
        // Nothing was recorded for any of them.
        assert!(
            backend
                .remote()
                .records()
                .list(None, false)
                .await
                .unwrap()
                .is_empty()
        );
        // What later pieces build is refused by name, and images are
        // listed as not examined.
        let data = backend.prepare_space(SpaceId::new()).await.unwrap();
        assert!(data.is_dir(), "the Hub makes a space's directory itself");
        let images = backend.images().await.unwrap();
        assert_eq!(images.len(), 1);
        assert!(images[0].undecided && !images[0].examined && images[0].id.is_none());
        let run = RunRef {
            run_id: openseat_types::id::RunId::new(),
            instance_id: InstanceId::new(),
        };
        assert_eq!(backend.run_was_started(&run).await, Some(false));
    }

    /// M1 (review of 6.1-H), stated again by piece 6.2-A (C36, C73 (2)):
    /// this kind makes a pod for each attempt of a run, and
    /// `survives_hub_restart` stays derived for runs, from a sentence
    /// that says what holds of a run's pod: a Hub that starts anew takes
    /// the run over. Runs are answered from the rows, not refused.
    #[tokio::test]
    async fn runs_are_derived_from_run_pods_that_a_new_hub_takes_over() {
        let dir = tempfile::tempdir().unwrap();
        let (backend, _cluster, _layout, _spec) = planned_on(dir.path());
        let run = RunRef {
            run_id: openseat_types::id::RunId::new(),
            instance_id: InstanceId::new(),
        };
        assert_eq!(
            backend.run_status(&run).await.unwrap(),
            RunStatus::Lost,
            "a run the rows do not know is lost, not refused"
        );
        assert_eq!(backend.run_was_started(&run).await, Some(false));
        assert!(backend.start_record_lasts());
        let caps = backend.capabilities();
        assert!(
            caps.moving_deadline,
            "the agent holds the moving deadline (6.3-B)"
        );
        let report = caps
            .report(Protection::SurvivesHubRestart)
            .expect("the column");
        match &report.runs {
            Established::Derived { from } => {
                assert!(
                    from.contains("takes the run over")
                        && from.contains("may_still_run")
                        && from.contains("moving deadline")
                        && !from.contains("before piece 6.3-B"),
                    "the sentence says what holds of a run's pod: {from}"
                );
                assert!(!from.contains("makes no pod"), "{from}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// L1: a pending protection stops no start in the set of backends, so
    /// the kind refuses content itself until its protections are
    /// established, and says so. Nothing is planned, made or recorded.
    #[tokio::test]
    async fn content_is_refused_by_name_while_the_protections_are_not_established() {
        let dir = tempfile::tempdir().unwrap();
        let (backend, _cluster, layout, spec) = planned_on(dir.path());
        let caps = backend.capabilities();
        // What the refusal rests on: the set would let this through.
        assert_eq!(
            caps.refuses_instance(&Protection::ALL),
            None,
            "a pending protection is not refused by the set"
        );
        for report in &caps.protections {
            let lasting = report.protection == Protection::SurvivesHubRestart;
            assert_eq!(
                matches!(report.instances, Established::Derived { .. }),
                lasting,
                "{report:?}"
            );
            // A build's pods are the cluster's as an instance's are
            // (what the first cluster showed: with this column pending
            // for builds, the default `require` refused every
            // deployment), and a run's would be: with that column
            // pending the Hub probed again for ever.
            for column in [&report.builds, &report.runs] {
                assert_eq!(
                    matches!(column, Established::Derived { .. }),
                    lasting,
                    "{report:?}"
                );
            }
            // A run survives a restart in C36's sense, and the column
            // says how: its holder lost, it may still run, and a new
            // holder takes it over.
            if let (true, Established::Derived { from }) = (lasting, &report.runs) {
                assert!(
                    from.contains("`may_still_run`") && from.contains("new holder"),
                    "{from}"
                );
            }
        }
        let error = backend.start(spec.clone()).await.unwrap_err();
        // The default `require` of the kind refuses a build for nothing
        // that the kind derives: only what a probe has yet to answer.
        let default_require = [
            Protection::FsIsolation,
            Protection::PeerIsolation,
            Protection::NetworkPolicy,
            Protection::SurvivesHubRestart,
        ];
        assert!(
            !caps
                .missing_for(&default_require, crate::backend::Work::Builds)
                .contains(&Protection::SurvivesHubRestart),
            "a build is refused for `survives_hub_restart`"
        );
        assert_eq!(error.code, ErrorCode::IsolationProtectionMissing, "{error}");
        assert!(
            error.message.contains("starts no content")
                && error.message.contains("not established"),
            "{error}"
        );
        assert!(error.message.contains("fs_isolation"), "{error}");
        assert!(crate::error::refused_before_start(&error), "{error}");
        assert!(!log_dir(&layout, &spec.instance_id).exists());
        assert!(
            backend
                .remote()
                .records()
                .list(None, false)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Piece 6.1-D3: a build's pod and a maintenance pod, as the builder
    /// of pods takes them.
    #[tokio::test]
    async fn a_builds_pod_and_a_maintenance_pod_are_pods_of_their_own_directories() {
        let Ok(dir) = tempfile::tempdir_in("/var/tmp") else {
            eprintln!("skipped: no temporary directory can be made in /var/tmp");
            return;
        };
        let (backend, cluster, _layout, spec) = planned_on(dir.path());
        super::super::tasks::check_planned_pods(&backend.tasks(), cluster.as_ref(), spec.space_id)
            .await;
    }
}
