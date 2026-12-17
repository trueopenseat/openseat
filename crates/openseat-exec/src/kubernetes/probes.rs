//! Probe pods (stage 6, piece 6.1-D2; C46): the pods that establish a
//! backend's protections and examine its images.
//!
//! A probe pod is a content pod of the kind `check`: the same three
//! containers, the same security settings and the same admission as a
//! pod of content, with the agent's image as its application's unless an
//! image is examined. Its workload is one command of the launcher, which
//! is in every pod: `probe seq ...` (the attempts, an answer each) or
//! `selftest`. The answers are the workload's output, which the agent
//! writes to the pod's log on the volume, where the Hub reads it.
//!
//! What holds for every probe pod:
//!
//! * it is compared with its plan as a pod of content is: the admitted
//!   object, the pod before its workload is started, and the agent's
//!   report (C28). A pod that differs is deleted and gives no answer;
//! * it never gets a secret: its environment is empty;
//! * it has no row. The label `openseat.io/kind: check` tells it from
//!   content: the sweep of pods without a row leaves it alone, and
//!   [`PodProbes::sweep`] deletes one that is past its time;
//! * it is deleted when it is done, with the directories the Hub made
//!   for it.
//!
//! [`PodProbes`] is what the establishment asks for: the tests give one
//! that answers as a cluster was seen to answer, and [`PodRunner`] is the
//! one over a [`Cluster`].

use super::kind::{DIR_MODE, made_by_the_hub};
use super::pod::{Content, LABEL_KIND, Mount, PodKind, RUNTIME_DEFAULT, Settings};
use super::uids::{CheckUid, UidClaims};
use crate::backend::BoxFuture;
use crate::remote::authority::HubCredentials;
use crate::remote::cluster::{
    Cluster, ClusterError, Expected, ExpectedMount, LABEL_BACKEND, LABEL_INSTALLATION,
    LABEL_INSTANCE, LABEL_OWNER, Pod, PodFailure, PodPlan, PodShape, Terminated, Waiting, pod_name,
};
use crate::remote::link::{AgentLink, LinkError, LinkParams, brief, error_code, error_message};
use crate::remote::machine::{exec_failure, reason, report_differs};
use openseat_types::helper_protocol::ProbeOutcome;
use openseat_types::id::InstanceId;
use openseat_types::paths::Layout;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a check pod may exist before the housekeeping deletes it: no
/// probe takes nearly as long.
pub const CHECK_POD_LIFE: Duration = Duration::from_secs(15 * 60);
/// The memory of a probe pod's application container.
pub const PROBE_MEMORY_BYTES: u64 = 256 * 1024 * 1024;

/// The CPU a probe pod's application asks for and is held to. What the
/// first cluster showed: at 500 m, with the agent's 100 m beside it, the
/// six pods of an establishment asked for 3.6 CPUs at once, and a small
/// node left some of them pending. No probe computes anything.
pub const PROBE_CPU_MILLIS: u64 = 200;
/// The most of a probe's output the Hub reads.
pub const MAX_ANSWER_BYTES: u64 = 256 * 1024;
/// The name every directory of the volume that is made for a probe
/// begins with, in `envs`: no environment's key has a `-`.
pub const CHECK_DIR_PREFIX: &str = "check-";
/// The file the Hub puts into a probe's directory.
pub const MARKER: &str = "marker";
/// The file the Hub puts at the volume's root for the probes: a pod that
/// can open it has more of the volume than its own directories. It is
/// written before a probe pod is made and stays, since probes of several
/// Hub processes use it at once.
pub const ROOT_MARKER: &str = ".openseat-check";
/// How long a pod's deletion is waited for.
const GONE_WAIT: Duration = Duration::from_secs(45);
/// The grace of the stop a probe asks for, in milliseconds.
const STOP_GRACE_MS: u64 = 1000;
/// How often a probe pod's status is read while its workload is waited
/// for, and how long the launcher's word of the end is waited for once
/// the status shows the application's container ended.
const STATUS_LOOK: Duration = Duration::from_secs(2);
const ENDED_WORD_WAIT: Duration = Duration::from_secs(2);
/// How long the pod's status is waited for after a workload that ended
/// before every probe had answered: a busy node shows a container's end
/// seconds after the launcher said it.
const STATUS_WAIT_CUT_SHORT: Duration = Duration::from_secs(20);

/// Whether a pod is a check pod, by its label.
pub fn is_check_pod(pod: &Pod) -> bool {
    pod.labels.get(LABEL_KIND).map(String::as_str) == Some(PodKind::Check.label())
}

/// What a probe pod's workload is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Work {
    /// `probe seq`: each inner list is one probe of the launcher, with
    /// its arguments.
    Probes(Vec<Vec<String>>),
    /// Any other mode of the launcher, with its arguments (`selftest`).
    Launcher(Vec<String>),
}

/// One probe pod, as the establishment asks for it.
#[derive(Clone, Debug)]
pub struct ProbePod {
    /// Which pod of the establishment this is (`instances-a`): for the
    /// operator, in the attempts' details.
    pub name: String,
    /// Its id: the pod's name and its directories follow from it.
    pub id: InstanceId,
    pub uid: u32,
    /// The label the network rules select by: `open`, or `deny`.
    pub network_open: bool,
    /// The application's image; `None` is the agent's own.
    pub image: Option<String>,
    pub work: Work,
    /// Whether a directory of the volume of its own is mounted, read-only
    /// ([`PodProbes::place`]), with the Hub's marker in it.
    pub own_dir: bool,
    /// Whether the workload is stopped through the agent once its last
    /// probe (`stay`) has answered, and how that went is kept (C49).
    pub stop: bool,
    /// How long the workload may take.
    pub time_limit: Duration,
}

impl ProbePod {
    pub fn new(name: &str, uid: u32, work: Work) -> ProbePod {
        ProbePod {
            name: name.to_owned(),
            id: InstanceId::new(),
            uid,
            network_open: false,
            image: None,
            work,
            own_dir: false,
            stop: false,
            time_limit: Duration::from_secs(90),
        }
    }
}

/// Why a probe pod gave no answer: a reason of §6 and what the operator
/// reads beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeFault {
    pub reason: &'static str,
    pub detail: String,
}

impl ProbeFault {
    pub fn new(reason: &'static str, detail: impl AsRef<str>) -> ProbeFault {
        ProbeFault {
            reason,
            detail: brief(detail.as_ref(), 400),
        }
    }
}

impl std::fmt::Display for ProbeFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason, self.detail)
    }
}

/// A probe pod that exists, was compared and whose agent answered. Its
/// workload has not started: the launcher waits for the environment.
pub struct Opened {
    pub id: InstanceId,
    /// The agent's address.
    pub address: Option<SocketAddr>,
    /// The agent's first-contact report.
    pub report: Value,
    pub node: Option<String>,
    live: Option<Box<Live>>,
}

impl Opened {
    /// An opened pod that is no pod: what a stand-in for the cluster
    /// answers.
    pub fn scripted(id: &InstanceId, address: Option<SocketAddr>, report: Value) -> Opened {
        Opened {
            id: id.clone(),
            address,
            report,
            node: None,
            live: None,
        }
    }
}

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened")
            .field("id", &self.id)
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

struct Live {
    pod_name: String,
    pod_uid: String,
    sent: Value,
    nonce: String,
    link: Arc<AgentLink>,
    dirs: Vec<PathBuf>,
    log: PathBuf,
    _probing: Probing,
}

/// What a probe pod's workload answered, and how the pod ended.
#[derive(Clone, Debug, Default)]
pub struct ProbeRun {
    /// Each line of the output that is a JSON object.
    pub answers: Vec<Value>,
    /// The launcher could not execute the command: the kernel's error.
    pub exec_failed: Option<String>,
    /// The workload ended, as the launcher said: its status and signal.
    pub ended: Option<(Option<i64>, Option<i64>)>,
    /// The application container's end in the pod's status.
    pub terminated: Option<Terminated>,
    /// The agent's answer to the stop ([`ProbePod::stop`]).
    pub stop: Option<Value>,
    /// Signals the launcher was refused (`signal_refused`, C49).
    pub signal_refused: Vec<String>,
    /// The application image's id from the pod's status (C58).
    pub image_id: Option<String>,
    /// The agent's image's id from the pod's status, when it is one.
    pub agent_image_id: Option<String>,
    /// That field as the node wrote it, when it is not an id.
    pub image_field: Option<String>,
    /// The application container's `imageID` (C58).
    pub image_digest_ref: Option<String>,
    pub fault: Option<ProbeFault>,
    /// Whether the pod was shown gone after its deletion.
    pub gone: bool,
}

impl ProbeRun {
    /// The answer of the probe `mode`, the `nth` of that mode.
    pub fn answer(&self, mode: &str, nth: usize) -> Option<&Value> {
        self.answers
            .iter()
            .filter(|a| a.get("probe").and_then(Value::as_str) == Some(mode))
            .nth(nth)
    }
}

/// What the establishment asks of probe pods.
pub trait PodProbes: Send + Sync + 'static {
    /// The directory of the volume the probe pod `id` has mounted, with
    /// [`MARKER`] in it.
    fn place(&self, id: &InstanceId) -> PathBuf;
    /// A file the Hub wrote at the volume's root, as a pod would name it:
    /// no pod has the root mounted, so no pod may be able to open it.
    /// (The root itself is no target: a pod has a directory of that
    /// name, which the runtime made as the parent of its mounts.)
    fn root_marker(&self) -> PathBuf;
    /// Makes the pod, compares it and connects to its agent.
    fn open<'a>(&'a self, pod: &'a ProbePod) -> BoxFuture<'a, Result<Opened, ProbeFault>>;
    /// Starts the workload, reads its answers, and deletes the pod.
    fn finish<'a>(&'a self, pod: &'a ProbePod, opened: Opened) -> BoxFuture<'a, ProbeRun>;
    /// Connects to `to` as if it were the agent of `of` (§3 P2: the Hub is
    /// offered a wrong agent). `Refused` when the connection was not
    /// accepted for the certificate's sake.
    fn offer_wrong_agent<'a>(
        &'a self,
        of: &'a Opened,
        to: SocketAddr,
    ) -> BoxFuture<'a, (ProbeOutcome, String)>;
    /// Deletes the check pods that are past their time, and what is left
    /// of their directories. The number of pods deleted.
    fn sweep(&self) -> BoxFuture<'_, Result<usize, String>>;
    /// As [`Self::sweep`], and deletes as well, whatever their age, the
    /// check pods that carry this Hub's own name as their owner and that
    /// this process is not probing with: what a start of the same Hub
    /// that was interrupted left. For the first establishment of a
    /// process. What the first cluster showed: a Hub whose start was cut
    /// short left its six probe pods, and the next start made six more
    /// beside them, on a node without room for twelve.
    fn sweep_own(&self) -> BoxFuture<'_, Result<usize, String>> {
        self.sweep()
    }
    /// The user ids every pod of this backend the cluster has now runs
    /// as, check pods and all others, one that is being deleted
    /// included, from a complete list: an id that is not among them is
    /// one no pod runs as (C18). A list that is not complete is an
    /// error: it shows nothing.
    fn pod_uids(&self) -> BoxFuture<'_, Result<BTreeSet<u32>, String>>;
}

/// How the runner's pods are made.
#[derive(Clone, Debug)]
pub enum Shape {
    /// Pods of a cluster: planned as content is (§2).
    Pods {
        settings: Box<Settings>,
        /// The user the Hub runs as: the owner of every directory it
        /// makes.
        hub_uid: u32,
    },
    /// The tests' pods, processes of this host: the launcher is the
    /// program at this path.
    #[cfg(feature = "host-pod")]
    Host { launcher: PathBuf },
}

/// The probe pods of one backend, over its cluster.
pub struct PodRunner {
    cluster: Arc<dyn Cluster>,
    creds: HubCredentials,
    layout: Layout,
    backend: String,
    installation: String,
    owner_name: String,
    /// How long a pod has to start and its agent to answer.
    pub startup: Duration,
    pub poll: Duration,
    /// After how long a check pod is past its time.
    pub life: Duration,
    /// The relay the Hub dials the probe pods' agents through, for a Hub
    /// outside with `agent_route = "relay"` (C87).
    pub route: Option<crate::remote::relay::RelayRoute>,
    shape: Shape,
    /// The ids of the pods that are being probed with now.
    live: Arc<Mutex<BTreeSet<String>>>,
    /// The pods this runner deleted that were not shown gone: the sweep
    /// removes their directories once a look shows them gone (C18).
    deleted: Mutex<Vec<Deleted>>,
}

/// A pod that was deleted and not shown gone, and what it has mounted.
struct Deleted {
    name: String,
    uid: Option<String>,
    dirs: Vec<PathBuf>,
}

/// A pod that is being probed with: its id is in the runner's set, which
/// the sweep leaves alone, until this is dropped. It is dropped when the
/// probe is over, and also when whoever probed gave up between `open`
/// and `finish` (a future that was dropped): the pod is then past its
/// time like any other check pod, and the sweep deletes it.
struct Probing {
    set: Arc<Mutex<BTreeSet<String>>>,
    id: String,
}

impl Drop for Probing {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// What a marker of the probes holds.
const MARKER_TEXT: &[u8] = b"openseat probe\n";

/// Makes a directory as the Hub makes every directory of the volume: its
/// own, the group given, mode `2770`.
fn make_dir(dir: &Path, group: Option<u32>) -> std::io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir(dir)?;
    if let Some(group) = group {
        std::os::unix::fs::chown(dir, None, Some(group))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(DIR_MODE))?;
    }
    Ok(())
}

/// The first [`MAX_ANSWER_BYTES`] of a file, as text.
fn read_capped(path: &Path) -> String {
    use std::io::Read;
    let Ok(file) = std::fs::OpenOptions::new().read(true).open(path) else {
        return String::new();
    };
    let mut bytes = Vec::new();
    let _ = file.take(MAX_ANSWER_BYTES).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The lines of a probe's output that are JSON objects.
pub fn answers_of(output: &str) -> Vec<Value> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(Value::is_object)
        .collect()
}

impl PodRunner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cluster: Arc<dyn Cluster>,
        creds: HubCredentials,
        layout: Layout,
        backend: &str,
        installation: &str,
        owner_name: &str,
        shape: Shape,
    ) -> PodRunner {
        PodRunner {
            cluster,
            creds,
            layout,
            backend: backend.to_owned(),
            installation: installation.to_owned(),
            owner_name: owner_name.to_owned(),
            startup: Duration::from_secs(180),
            poll: Duration::from_millis(500),
            life: CHECK_POD_LIFE,
            route: None,
            shape,
            live: Arc::new(Mutex::new(BTreeSet::new())),
            deleted: Mutex::default(),
        }
    }

    /// Whether the pods have a status of the cluster's own.
    fn real_pods(&self) -> bool {
        match &self.shape {
            Shape::Pods { .. } => true,
            #[cfg(feature = "host-pod")]
            Shape::Host { .. } => false,
        }
    }

    fn live(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn log_dir(&self, id: &InstanceId) -> PathBuf {
        match &self.shape {
            Shape::Pods { .. } => super::kind::log_dir(&self.layout, id),
            #[cfg(feature = "host-pod")]
            Shape::Host { .. } => crate::host_pod::log_dir(&self.layout, id),
        }
    }

    /// The launcher as the pod's workload names it.
    fn launcher(&self, id: &InstanceId) -> String {
        match &self.shape {
            Shape::Pods { settings, .. } => self
                .layout
                .instance_run_dir(id)
                .join(&settings.layout.launcher_name)
                .to_string_lossy()
                .into_owned(),
            #[cfg(feature = "host-pod")]
            Shape::Host { launcher } => launcher.to_string_lossy().into_owned(),
        }
    }

    fn command(&self, pod: &ProbePod) -> Vec<String> {
        let mut command = vec![self.launcher(&pod.id)];
        match &pod.work {
            Work::Probes(probes) => {
                command.extend(["probe".to_owned(), "seq".to_owned()]);
                for (n, probe) in probes.iter().enumerate() {
                    if n > 0 {
                        command.push("+".to_owned());
                    }
                    command.extend(probe.iter().cloned());
                }
            }
            Work::Launcher(args) => command.extend(args.iter().cloned()),
        }
        command
    }

    /// Makes the directories of the pod and the probes' markers. Each is
    /// one guarded call that is awaited: a volume that does not answer
    /// holds no thread of the runtime, and fails the pod after the
    /// pool's limit.
    async fn make_places(&self, pod: &ProbePod) -> Result<(), ProbeFault> {
        use openseat_types::shared::files;
        let id = &pod.id;
        let group = match &self.shape {
            Shape::Pods { settings, .. } => Some(settings.volume_group),
            #[cfg(feature = "host-pod")]
            Shape::Host { .. } => None,
        };
        let made = async |dir: PathBuf| {
            let at = dir.clone();
            files::call(move || make_dir(&at, group))
                .await
                .map_err(|e| {
                    tracing::warn!(backend = %self.backend, directory = %dir.display(), error = %e,
                    "a probe pod's directory cannot be made");
                    ProbeFault::new(
                        reason::VOLUME_MISMATCH,
                        format!("a directory of the volume for a probe pod cannot be made: {e}"),
                    )
                })
        };
        made(self.log_dir(id)).await?;
        if !pod.own_dir {
            return Ok(());
        }
        let place = self.place(id);
        made(place.clone()).await?;
        let marker = place.join(MARKER);
        files::call(move || std::fs::write(marker, MARKER_TEXT))
            .await
            .map_err(|e| {
                ProbeFault::new(
                    reason::VOLUME_MISMATCH,
                    format!("the marker of a probe pod's directory cannot be written: {e}"),
                )
            })?;
        // What no pod may open: without it the probe of the volume's
        // root would be refused for a file that is not there.
        let root = self.root_marker();
        files::call(move || {
            if root.is_file() {
                return Ok(());
            }
            std::fs::write(&root, MARKER_TEXT)
        })
        .await
        .map_err(|e| {
            ProbeFault::new(
                reason::VOLUME_MISMATCH,
                format!("the probes' marker at the volume's root cannot be written: {e}"),
            )
        })
    }

    /// The plan of the pod, and its directories, which [`make_places`]
    /// made. Nothing was asked of the cluster.
    ///
    /// [`make_places`]: Self::make_places
    fn plan(&self, pod: &ProbePod, nonce: &str) -> Result<(PodPlan, Vec<PathBuf>), ProbeFault> {
        let id = &pod.id;
        let log = self.log_dir(id);
        let place = self.place(id);
        let mut dirs = vec![log.clone()];
        if pod.own_dir {
            dirs.push(place.clone());
        }
        let labels: BTreeMap<String, String> = [
            (LABEL_INSTALLATION, self.installation.clone()),
            (LABEL_BACKEND, self.backend.clone()),
            (LABEL_INSTANCE, id.to_string()),
            (LABEL_OWNER, self.owner_name.clone()),
            (LABEL_KIND, PodKind::Check.label().to_owned()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let mut plan = PodPlan {
            name: pod_name(id.as_str()),
            instance_id: id.to_string(),
            labels,
            nonce: nonce.to_owned(),
            installation: self.installation.clone(),
            authorities: self.creds.authorities().get().pems(),
            uid: pod.uid,
            command: self.command(pod),
            // The pod's own writable directory.
            workdir: PathBuf::from("/tmp"),
            app_socket: self.layout.instance_socket(id),
            hub_socket: None,
            run_dir: self.layout.instance_run_dir(id),
            log_dir: log.clone(),
            shape: PodShape {
                containers: vec!["agent".to_owned(), "app".to_owned()],
                volumes: Vec::new(),
                uid: pod.uid,
                fixed: BTreeMap::new(),
            },
            expected: Expected {
                uid: Some(pod.uid),
                ..Expected::default()
            },
            content: None,
        };
        match &self.shape {
            Shape::Pods { settings, hub_uid } => {
                let mut mounts = Vec::new();
                if pod.own_dir {
                    let key = format!("{CHECK_DIR_PREFIX}{id}");
                    mounts.push(Mount::environment(&key, &place));
                }
                mounts.push(Mount::instance_log(id.as_str(), &log));
                let mut expected = Vec::<ExpectedMount>::new();
                for mount in &mounts {
                    // C55: as for a pod of content, the agent must report each
                    // directory as the Hub made it.
                    let as_made = made_by_the_hub(
                        self.layout.data_dir(),
                        mount.path(),
                        *hub_uid,
                        settings.volume_group,
                    )
                    .map_err(|not| {
                        tracing::warn!(backend = %self.backend, "{}", not.detail);
                        ProbeFault::new(
                            reason::VOLUME_MISMATCH,
                            format!(
                                "the directory `{}` of the volume {}",
                                mount.sub_path(),
                                not.said
                            ),
                        )
                    })?;
                    expected.push(as_made);
                }
                let profile = settings.apparmor_profile.as_str();
                let named = profile != RUNTIME_DEFAULT;
                plan.expected = Expected {
                    uid: Some(pod.uid),
                    gid: Some(settings.volume_group),
                    architecture: Some(super::kind::reported_architecture(&settings.architecture)),
                    readonly_root: Some(true),
                    no_new_privs: Some(true),
                    cap_eff: Some(super::kind::NO_CAPABILITIES.to_owned()),
                    // The runtime's default has the runtime's name for it:
                    // the probe is what records it (C49 (5)).
                    apparmor: named.then(|| profile.to_owned()),
                    apparmor_stacked: named,
                    apparmor_mode: named.then(|| "enforce".to_owned()),
                    image_id: None,
                    image_digests: Vec::new(),
                    mounts: Some(expected),
                };
                plan.content = Some(Arc::new(Content {
                    kind: PodKind::Check,
                    space: String::new(),
                    version: String::new(),
                    network_open: pod.network_open,
                    spec_hash: String::new(),
                    image: pod
                        .image
                        .clone()
                        .unwrap_or_else(|| settings.agent_image.clone()),
                    memory_bytes: PROBE_MEMORY_BYTES,
                    cpu_millis: PROBE_CPU_MILLIS,
                    mounts,
                    proxy_port: None,
                    active_deadline_seconds: None,
                }));
            }
            #[cfg(feature = "host-pod")]
            Shape::Host { .. } => {
                // A process of this host runs as the tests do; the id
                // of `build_uids` is a name only, which the list shows
                // as a cluster shows a pod's.
                let own = rustix::process::getuid().as_raw();
                plan.uid = own;
                plan.expected.uid = Some(own);
            }
        }
        Ok((plan, dirs))
    }

    fn remove_dirs(&self, dirs: &[PathBuf]) {
        // The gate of `hub.lock` (C89): no directory of the volume is
        // removed while it is shut. They are found again by the next sweep
        // (a directory with no pod).
        if let Err(e) = openseat_types::shared::files::gate() {
            tracing::debug!(backend = %self.backend, error = %e,
                "a probe pod's directories are left: the gate of hub.lock is shut");
            return;
        }
        for dir in dirs {
            if let Err(e) = std::fs::remove_dir_all(dir)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(backend = %self.backend, directory = %dir.display(), error = %e,
                    "a probe pod's directory could not be removed");
            }
        }
    }

    /// Deletes a pod and waits until a `get` shows it gone.
    async fn delete(&self, name: &str, uid: Option<&str>) -> bool {
        if let Err(e) = self.cluster.delete(name, uid).await
            && e != ClusterError::Changed
        {
            tracing::warn!(backend = %self.backend, pod = %name, error = %e,
                "a probe pod could not be deleted; the housekeeping tries again");
            return false;
        }
        let until = tokio::time::Instant::now() + GONE_WAIT;
        loop {
            match self.cluster.get(name).await {
                Ok(None) => return true,
                Ok(Some(pod)) if uid.is_some_and(|u| u != pod.uid) => return true,
                _ => {}
            }
            if tokio::time::Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    /// Deletes a pod that gives no answer. Its directories are removed
    /// once a look shows it gone (C18): a pod in its grace still has
    /// them mounted. Otherwise they stay for the sweep.
    async fn abandon(&self, name: &str, uid: Option<&str>, dirs: &[PathBuf]) {
        let gone = self.delete(name, uid).await;
        self.remove_when_gone(gone, name, uid, dirs);
    }

    /// Removes the directories of a deleted pod that was shown gone, or
    /// keeps them for the sweep.
    fn remove_when_gone(&self, gone: bool, name: &str, uid: Option<&str>, dirs: &[PathBuf]) {
        if gone {
            self.remove_dirs(dirs);
        } else {
            self.deleted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(Deleted {
                    name: name.to_owned(),
                    uid: uid.map(str::to_owned),
                    dirs: dirs.to_vec(),
                });
        }
    }

    /// Whether a look shows the pod `name` gone: none of that name, or
    /// another of it.
    async fn shown_gone(&self, name: &str, uid: Option<&str>) -> bool {
        match self.cluster.get(name).await {
            Ok(None) => true,
            Ok(Some(now)) => uid.is_some_and(|uid| uid != now.uid),
            Err(_) => false,
        }
    }

    async fn open_pod(&self, pod: &ProbePod) -> Result<Opened, ProbeFault> {
        let id = &pod.id;
        let nonce = crate::remote::machine::one_time_value().map_err(|e| {
            ProbeFault::new(
                reason::RUNTIME_UNAVAILABLE,
                format!("no one-time value could be made for the probe pod's agent: {e}"),
            )
        })?;
        self.live().insert(id.to_string());
        // Whatever ends this, also the caller giving up: the id leaves
        // the set.
        let probing = Probing {
            set: self.live.clone(),
            id: id.to_string(),
        };
        let planned = match self.make_places(pod).await {
            Ok(()) => self.plan(pod, &nonce),
            Err(fault) => Err(fault),
        };
        let (plan, dirs) = match planned {
            Ok(planned) => planned,
            Err(fault) => {
                self.remove_dirs(&[self.log_dir(id), self.place(id)]);
                return Err(fault);
            }
        };
        let name = plan.name.clone();
        let sent = match self.cluster.planned(&plan) {
            Ok(sent) => sent,
            Err(e) => {
                self.remove_dirs(&dirs);
                return Err(ProbeFault::new(reason::FORBIDDEN, e.to_string()));
            }
        };
        let created = match self.cluster.create(&plan, &sent).await {
            Ok(pod) => pod,
            Err(e) => {
                let why = match &e {
                    ClusterError::Refused(_) => reason::FORBIDDEN,
                    ClusterError::Quota(_) => reason::NO_CAPACITY,
                    _ => reason::RUNTIME_UNAVAILABLE,
                };
                match &e {
                    // The API refused the pod: it made none, and the
                    // directories go at once.
                    ClusterError::Refused(_) | ClusterError::Quota(_) => self.remove_dirs(&dirs),
                    // An answer that was lost may have left a pod.
                    _ => self.abandon(&name, None, &dirs).await,
                }
                return Err(ProbeFault::new(why, e.to_string()));
            }
        };
        let uid = created.uid.clone();
        // C28: the pod as admitted against the plan.
        let differs = self.cluster.differences(&sent, &created);
        if !differs.is_empty() {
            self.abandon(&name, Some(&uid), &dirs).await;
            return Err(ProbeFault::new(
                reason::POD_MUTATED,
                format!(
                    "the admitted pod differs from the one that was sent: {}",
                    differs.join("; ")
                ),
            ));
        }
        let deadline = tokio::time::Instant::now() + self.startup;
        let mut last = created;
        let fault = loop {
            if last.address.is_some() && last.agent_running {
                break None;
            }
            if let Some(failure) = &last.failure {
                let why = match failure {
                    PodFailure::Evicted(_) => reason::POD_EVICTED,
                    _ => reason::RUNTIME_UNAVAILABLE,
                };
                break Some(ProbeFault::new(why, failure.detail()));
            }
            if let Some(t) = &last.terminated {
                break Some(ProbeFault::new(
                    reason::RUNTIME_UNAVAILABLE,
                    format!("the pod ended with {} before it answered", t.code),
                ));
            }
            if tokio::time::Instant::now() >= deadline {
                let (why, detail) = match &last.waiting {
                    Some(Waiting::Unschedulable(m)) => (reason::NO_CAPACITY, m.clone()),
                    Some(Waiting::ImagePull(m)) => (reason::IMAGE_MISSING, m.clone()),
                    Some(Waiting::Runtime(m)) => (reason::RUNTIME_UNAVAILABLE, m.clone()),
                    Some(Waiting::Volume(m)) => (reason::VOLUME_MISMATCH, m.clone()),
                    None => (
                        reason::RUNTIME_UNAVAILABLE,
                        "the pod did not start in time".to_owned(),
                    ),
                };
                break Some(ProbeFault::new(why, detail));
            }
            tokio::time::sleep(self.poll).await;
            match self.cluster.get(&name).await {
                Ok(Some(p)) => last = p,
                Ok(None) => {
                    break Some(ProbeFault::new(reason::POD_GONE, "the pod disappeared"));
                }
                Err(_) => {}
            }
        };
        if let Some(fault) = fault {
            self.abandon(&name, Some(&uid), &dirs).await;
            return Err(fault);
        }
        // The pod as it is now, not as the create call answered: a
        // change made right after admission shows only in a later look.
        match self.cluster.get(&name).await {
            Ok(Some(p)) => last = p,
            Ok(None) => {
                self.abandon(&name, Some(&uid), &dirs).await;
                return Err(ProbeFault::new(reason::POD_GONE, "the pod disappeared"));
            }
            // It is read again before the workload is started.
            Err(_) => {}
        }
        if let Some(differs) = self.differs(&sent, &last, &uid) {
            self.abandon(&name, Some(&uid), &dirs).await;
            return Err(ProbeFault::new(reason::POD_MUTATED, differs));
        }
        let Some(address) = last.address else {
            self.abandon(&name, Some(&uid), &dirs).await;
            return Err(ProbeFault::new(
                reason::RUNTIME_UNAVAILABLE,
                "the pod has no address",
            ));
        };
        let link = loop {
            let identity = match self.creds.issue() {
                Ok(identity) => identity,
                Err(e) => {
                    self.abandon(&name, Some(&uid), &dirs).await;
                    return Err(ProbeFault::new(reason::RUNTIME_UNAVAILABLE, e.to_string()));
                }
            };
            let mut params = LinkParams::new(address, identity, id.as_str(), now_ms() as u64);
            params.via = self.route.clone();
            params.nonce = Some(nonce.clone());
            match AgentLink::connect(params).await {
                Ok(link) => break Arc::new(link),
                Err(e) => {
                    let ended = match &e {
                        LinkError::Identity(m) => {
                            Some((reason::POD_MUTATED, format!("the agent: {m}")))
                        }
                        // C86: the agent's image is older than the
                        // binding, which every new pod needs; `check`
                        // names it.
                        LinkError::Unbound(m) => {
                            Some((reason::AGENT_UNBOUND, format!("the agent: {m}")))
                        }
                        LinkError::Agent { code, message, .. } => Some((
                            reason::RUNTIME_UNAVAILABLE,
                            format!("the agent answered {code}: {message}"),
                        )),
                        _ if tokio::time::Instant::now() >= deadline => {
                            Some((reason::RUNTIME_UNAVAILABLE, e.to_string()))
                        }
                        _ => None,
                    };
                    if let Some((why, detail)) = ended {
                        self.abandon(&name, Some(&uid), &dirs).await;
                        return Err(ProbeFault::new(why, detail));
                    }
                    tokio::time::sleep(self.poll).await;
                }
            }
        };
        // C28: what the agent runs as, before its workload is started.
        if let Some(why) = report_differs(
            link.report(),
            &plan.expected,
            Some(self.layout.data_dir()),
            &self.backend,
        ) {
            link.close();
            self.abandon(&name, Some(&uid), &dirs).await;
            return Err(ProbeFault::new(why.code, why.detail));
        }
        Ok(Opened {
            id: id.clone(),
            address: Some(address),
            report: Value::Object(link.report().clone()),
            node: last.node.clone(),
            live: Some(Box::new(Live {
                pod_name: name,
                pod_uid: uid,
                sent,
                nonce,
                link,
                log: plan.log_dir.join(openseat_agent::logs::LOG_NAME),
                dirs,
                _probing: probing,
            })),
        })
    }

    fn differs(&self, sent: &Value, pod: &Pod, uid: &str) -> Option<String> {
        if pod.uid != uid {
            return Some("the pod was replaced by another of its name".to_owned());
        }
        let differs = self.cluster.differences(sent, pod);
        (!differs.is_empty()).then(|| {
            format!(
                "the pod differs from the one that was sent: {}",
                differs.join("; ")
            )
        })
    }

    async fn run_workload(&self, pod: &ProbePod, live: &Live, run: &mut ProbeRun) {
        // C28, immediately before the workload is started.
        match self.cluster.get(&live.pod_name).await {
            Ok(Some(p)) => {
                if let Some(differs) = self.differs(&live.sent, &p, &live.pod_uid) {
                    run.fault = Some(ProbeFault::new(reason::POD_MUTATED, differs));
                    return;
                }
            }
            Ok(None) => {
                run.fault = Some(ProbeFault::new(reason::POD_GONE, "the pod disappeared"));
                return;
            }
            Err(e) => {
                run.fault = Some(ProbeFault::new(
                    reason::RUNTIME_UNAVAILABLE,
                    format!("the pod could not be read again before its workload: {e}"),
                ));
                return;
            }
        }
        let mut events = live.link.events();
        // The environment is empty: a probe pod never gets a secret.
        let answer = live
            .link
            .request(
                json!({"type": "env", "entries": []}),
                Duration::from_secs(30),
            )
            .await;
        match answer {
            Ok(m) if error_code(&m).is_none() => {}
            Ok(m) => {
                run.fault = Some(ProbeFault::new(
                    reason::RUNTIME_UNAVAILABLE,
                    format!(
                        "the agent answered {}: {}",
                        brief(error_code(&m).unwrap_or(""), 64),
                        error_message(&m)
                    ),
                ));
                return;
            }
            Err(e) => {
                run.fault = Some(ProbeFault::new(reason::RUNTIME_UNAVAILABLE, e.to_string()));
                return;
            }
        }
        let expected = match &pod.work {
            Work::Probes(probes) => probes.len(),
            Work::Launcher(_) => 1,
        };
        let mut until = tokio::time::Instant::now() + pod.time_limit;
        let mut stop_asked = false;
        // The application's container may end with no word of its
        // launcher: the cluster ends a container that went over its
        // memory as a whole, launcher and all. The pod's status shows that
        // end, so it is looked at while waiting; the launcher's own word,
        // where there is one, gets a moment more to arrive.
        let mut look = tokio::time::Instant::now() + STATUS_LOOK;
        let mut seen_ended = false;
        loop {
            if !seen_ended && tokio::time::Instant::now() >= look {
                look = tokio::time::Instant::now() + STATUS_LOOK;
                if let Ok(Some(p)) = self.cluster.get(&live.pod_name).await
                    && p.terminated.is_some()
                {
                    // Kept: the look after the wait may get no answer.
                    run.terminated = p.terminated;
                    seen_ended = true;
                    until = until.min(tokio::time::Instant::now() + ENDED_WORD_WAIT);
                }
            }
            if pod.stop && !stop_asked {
                let answers = answers_of(&read_capped(&live.log));
                if answers.len() >= expected {
                    stop_asked = true;
                    let asked = live
                        .link
                        .request(
                            json!({"type": "stop", "grace_ms": STOP_GRACE_MS}),
                            Duration::from_millis(STOP_GRACE_MS) + Duration::from_secs(15),
                        )
                        .await;
                    run.stop = Some(match asked {
                        Ok(m) => Value::Object(m),
                        Err(e) => json!({"error": e.to_string()}),
                    });
                }
            }
            if tokio::time::Instant::now() >= until {
                break;
            }
            let event = tokio::time::timeout(Duration::from_millis(200), events.recv()).await;
            let Ok(event) = event else { continue };
            let Ok(m) = event else {
                if live.link.is_closed() {
                    break;
                }
                continue;
            };
            match m.get("type").and_then(Value::as_str) {
                Some("exec_failed") => {
                    run.exec_failed = Some(
                        m.get("errno")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    );
                    break;
                }
                Some("signal_refused") => {
                    run.signal_refused
                        .push(brief(&Value::Object(m.clone()).to_string(), 200));
                }
                Some("ended") => {
                    run.ended = Some((
                        m.get("code").and_then(Value::as_i64),
                        m.get("signal").and_then(Value::as_i64),
                    ));
                    break;
                }
                _ => {}
            }
        }
        // The output is written a moment after the launcher's word.
        let settle = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            run.answers = answers_of(&read_capped(&live.log));
            if run.answers.len() >= expected || tokio::time::Instant::now() >= settle {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The pod's own status: the application's end and its image.
        // A workload that ended before every probe answered was ended by
        // someone: the status, which says by whom, is waited for longer.
        let cut_short = run.answers.len() < expected;
        let wait = if cut_short {
            STATUS_WAIT_CUT_SHORT
        } else {
            Duration::from_secs(5)
        };
        let settle = tokio::time::Instant::now() + wait;
        loop {
            // A look that got no answer is tried again: the status is what
            // tells a container ended for its memory from a probe that
            // said nothing.
            let looked = self.cluster.get(&live.pod_name).await;
            let answered = looked.is_ok();
            if let Ok(Some(p)) = looked {
                run.image_field = p
                    .object
                    .as_ref()
                    .and_then(|o| image_field(o, super::pod::CONTAINER_APP));
                run.agent_image_id = p
                    .object
                    .as_ref()
                    .and_then(|o| image_field(o, super::pod::CONTAINER_AGENT))
                    .filter(|id| is_image_id(id));
                run.image_id = p.image_id;
                run.image_digest_ref = p.image_digest_ref;
                if p.terminated.is_some() {
                    run.terminated = p.terminated;
                }
            }
            // Cut short, the end is waited for whether or not the
            // launcher said a word: a container the cluster ended for its
            // memory ends with its launcher, so no word comes, and the
            // kubelet can write that end some seconds after the wait for
            // the workload gave up (what left `resource_limits` pending
            // on a busy node, "the probe gave no answer").
            let ended = run.ended.is_some() || run.exec_failed.is_some();
            let done = if cut_short {
                run.terminated.is_some()
            } else {
                !ended || run.terminated.is_some() || !self.real_pods()
            };
            if (answered && done) || tokio::time::Instant::now() >= settle {
                break;
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    async fn sweep_now(&self, own_too: bool) -> Result<usize, String> {
        // What deleted pods left, once they are shown gone.
        let waiting = std::mem::take(&mut *self.deleted.lock().unwrap_or_else(|e| e.into_inner()));
        for pod in waiting {
            let gone = self.shown_gone(&pod.name, pod.uid.as_deref()).await;
            self.remove_when_gone(gone, &pod.name, pod.uid.as_deref(), &pod.dirs);
        }
        let listed = self
            .cluster
            .list(&self.installation, &self.backend)
            .await
            .map_err(|e| e.to_string())?;
        let live = self.live().clone();
        let old = now_ms() - self.life.as_millis() as i64;
        let mut deleted = 0;
        // The directories of every check pod the list has stay: also
        // those of one that is being deleted.
        let mut kept: BTreeSet<String> = live.clone();
        for pod in listed.pods.iter().filter(|p| is_check_pod(p)) {
            let id = pod.labels.get(LABEL_INSTANCE).cloned().unwrap_or_default();
            kept.insert(id.clone());
            // A pod of this Hub's own name that this process does not
            // probe with was left by the process before it.
            let left_by_me = own_too && pod.labels.get(LABEL_OWNER) == Some(&self.owner_name);
            if live.contains(&id) || (pod.created_ms > old && !left_by_me) {
                continue;
            }
            if self.cluster.delete(&pod.name, Some(&pod.uid)).await.is_ok() {
                deleted += 1;
                // C18: its directories go once a look shows it gone;
                // until then a later sweep finds them.
                let gone = self.shown_gone(&pod.name, Some(&pod.uid)).await;
                if let Ok(id) = id.parse::<InstanceId>() {
                    let dirs = [self.log_dir(&id), self.place(&id)];
                    self.remove_when_gone(gone, &pod.name, Some(&pod.uid), &dirs);
                }
            }
        }
        // Directories a Hub that ended left: only with a complete list,
        // which shows that no pod has them.
        if listed.complete {
            let envs = self.layout.data_dir().join("envs");
            for entry in std::fs::read_dir(&envs).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(id) = name.strip_prefix(CHECK_DIR_PREFIX) else {
                    continue;
                };
                let aged = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|at| at.elapsed().ok())
                    .is_some_and(|age| age > self.life);
                if aged
                    && !kept.contains(id)
                    && let Ok(id) = id.parse::<InstanceId>()
                {
                    self.remove_dirs(&[self.log_dir(&id), self.place(&id)]);
                }
            }
        }
        Ok(deleted)
    }
}

/// The `image` field of a container's status, as the node wrote it.
///
/// What a cluster showed (k3s 1.37, containerd 2.3): for an image the
/// node holds by its digest alone the field is the image's id; for one it
/// also holds under a tag, the field is that tag, whatever the pod named.
pub fn image_field(object: &Value, container: &str) -> Option<String> {
    object
        .pointer("/status/containerStatuses")?
        .as_array()?
        .iter()
        .find(|s| s.get("name").and_then(Value::as_str) == Some(container))?
        .get("image")?
        .as_str()
        .map(|s| brief(s, 200))
}

pub use crate::remote::cluster::is_image_id;

/// What the owner name of a run of `openseat-hub check` begins with.
pub const CHECK_OWNER_PREFIX: &str = "check-";

/// The owner name of one run of `openseat-hub check`: `check-` and 12
/// random letters and digits, its own for each run. A run deletes, young
/// as they are, only the check pods of its own name that it is not
/// probing with ([`PodProbes::sweep_own`]): two runs at once leave each
/// other's alone, and what a run that died left goes by its age, as any
/// other check pod does.
pub fn check_run_owner() -> String {
    format!("{CHECK_OWNER_PREFIX}{}", InstanceId::new())
}

impl PodProbes for PodRunner {
    fn place(&self, id: &InstanceId) -> PathBuf {
        self.layout.environment(&format!("{CHECK_DIR_PREFIX}{id}"))
    }

    fn root_marker(&self) -> PathBuf {
        self.layout.data_dir().join(ROOT_MARKER)
    }

    fn open<'a>(&'a self, pod: &'a ProbePod) -> BoxFuture<'a, Result<Opened, ProbeFault>> {
        Box::pin(self.open_pod(pod))
    }

    fn finish<'a>(&'a self, pod: &'a ProbePod, opened: Opened) -> BoxFuture<'a, ProbeRun> {
        Box::pin(async move {
            let mut run = ProbeRun::default();
            let Some(live) = opened.live else {
                run.fault = Some(ProbeFault::new(
                    reason::RUNTIME_UNAVAILABLE,
                    "the probe pod is not one of this cluster",
                ));
                return run;
            };
            self.run_workload(pod, &live, &mut run).await;
            if run.exec_failed.as_deref().and_then(exec_failure)
                == Some(reason::IMAGE_WRONG_PLATFORM)
            {
                run.fault = Some(ProbeFault::new(
                    reason::IMAGE_WRONG_PLATFORM,
                    "the launcher could not execute the command: exec format error",
                ));
            }
            live.link.close();
            run.gone = self.delete(&live.pod_name, Some(&live.pod_uid)).await;
            // C18: what a pod mounts stays until the pod is shown gone;
            // the sweep removes it then.
            self.remove_when_gone(run.gone, &live.pod_name, Some(&live.pod_uid), &live.dirs);
            run
        })
    }

    fn offer_wrong_agent<'a>(
        &'a self,
        of: &'a Opened,
        to: SocketAddr,
    ) -> BoxFuture<'a, (ProbeOutcome, String)> {
        Box::pin(async move {
            let Some(live) = &of.live else {
                return (
                    ProbeOutcome::NotAttempted,
                    "the probe pod is not one of this cluster".to_owned(),
                );
            };
            let identity = match self.creds.issue() {
                Ok(identity) => identity,
                Err(e) => return (ProbeOutcome::NotAttempted, e.to_string()),
            };
            let mut params = LinkParams::new(to, identity, of.id.as_str(), now_ms() as u64);
            params.via = self.route.clone();
            params.nonce = Some(live.nonce.clone());
            match AgentLink::connect(params).await {
                Ok(link) => {
                    link.close();
                    (
                        ProbeOutcome::Allowed,
                        "the Hub accepted another pod's agent as this one's".to_owned(),
                    )
                }
                Err(LinkError::Identity(m)) => (ProbeOutcome::Refused, m),
                Err(e) => (ProbeOutcome::Unknown, e.to_string()),
            }
        })
    }

    fn sweep(&self) -> BoxFuture<'_, Result<usize, String>> {
        Box::pin(self.sweep_now(false))
    }

    fn sweep_own(&self) -> BoxFuture<'_, Result<usize, String>> {
        Box::pin(self.sweep_now(true))
    }

    fn pod_uids(&self) -> BoxFuture<'_, Result<BTreeSet<u32>, String>> {
        Box::pin(async move {
            let listed = self
                .cluster
                .list(&self.installation, &self.backend)
                .await
                .map_err(|e| e.to_string())?;
            if !listed.complete {
                return Err("the list of pods is not complete".to_owned());
            }
            Ok(listed.pods.iter().map(|p| p.shape.uid).collect())
        })
    }
}

/// The user ids no check may be given beside those that are claimed:
/// `held` (the open rows of builds) and those the pods of the cluster
/// run as now (C18). A list that could not be had adds nothing; the
/// claims hold what builds and checks hold.
pub(super) async fn held_with_pods(probes: &dyn PodProbes, held: &BTreeSet<u32>) -> BTreeSet<u32> {
    let mut all = held.clone();
    match probes.pod_uids().await {
        Ok(of_pods) => all.extend(of_pods),
        Err(e) => tracing::warn!("the pods could not be listed for their user ids: {e}"),
    }
    all
}

/// Takes an id of `build_uids` for a check (`what`), none of `held` and
/// none a pod runs as. `None` when every id is held, or the claims
/// cannot be written.
pub(super) async fn take_uid<'a>(
    claims: &'a UidClaims,
    probes: &dyn PodProbes,
    what: &str,
    held: &BTreeSet<u32>,
) -> Option<CheckUid<'a>> {
    let elsewhere = held_with_pods(probes, held).await;
    match claims.take_for_check(what, &elsewhere).await {
        Ok(taken) => taken,
        Err(e) => {
            tracing::warn!("a user id of `build_uids` could not be claimed for a check: {e}");
            None
        }
    }
}

/// The checks that held `uids` are over and their pods deleted: each id
/// is given back when a fresh, complete list shows no pod running as it
/// (C18). The others stay claimed, for the housekeeping.
pub(super) async fn give_uids(claims: &UidClaims, probes: &dyn PodProbes, uids: Vec<CheckUid<'_>>) {
    if uids.is_empty() {
        return;
    }
    let in_use = probes.pod_uids().await;
    for uid in uids {
        let unused = in_use.as_ref().is_ok_and(|ids| !ids.contains(&uid.uid()));
        if !unused {
            tracing::info!(
                uid = uid.uid(),
                "a check's user id stays held: its pod is not shown gone yet"
            );
        }
        claims.give_check(uid, unused).await;
    }
}

/// Probe pods whose user id is still their check's when they are made:
/// before each pod the claim of its id is refreshed
/// ([`UidClaims::refresh_check`]), and a pod whose claim is gone or
/// another holder's is not made. `openseat-hub check` beside a running
/// Hub is a second process on the claims; a check that outlived the 15
/// minutes of its claim would otherwise make its next pod as an id a
/// build has taken since.
pub struct Claimed {
    inner: Arc<dyn PodProbes>,
    claims: Arc<UidClaims>,
}

impl Claimed {
    pub fn over(inner: Arc<dyn PodProbes>, claims: Arc<UidClaims>) -> Arc<dyn PodProbes> {
        Arc::new(Claimed { inner, claims })
    }
}

impl PodProbes for Claimed {
    fn place(&self, id: &InstanceId) -> PathBuf {
        self.inner.place(id)
    }
    fn root_marker(&self) -> PathBuf {
        self.inner.root_marker()
    }
    fn open<'a>(&'a self, pod: &'a ProbePod) -> BoxFuture<'a, Result<Opened, ProbeFault>> {
        Box::pin(async move {
            match self.claims.refresh_check(pod.uid).await {
                Ok(true) => self.inner.open(pod).await,
                Ok(false) => Err(ProbeFault::new(
                    reason::NO_CAPACITY,
                    format!(
                        "the claim of the user id {} is no longer this check's (another Hub \
                         process gave it back, and a build may run as it now): the pod `{}` \
                         was not made. Run the check again",
                        pod.uid, pod.name
                    ),
                )),
                Err(e) => Err(ProbeFault::new(
                    reason::NO_CAPACITY,
                    format!(
                        "the claim of the user id {} could not be refreshed, so the pod `{}` \
                         was not made: {e}",
                        pod.uid, pod.name
                    ),
                )),
            }
        })
    }
    fn finish<'a>(&'a self, pod: &'a ProbePod, opened: Opened) -> BoxFuture<'a, ProbeRun> {
        self.inner.finish(pod, opened)
    }
    fn offer_wrong_agent<'a>(
        &'a self,
        of: &'a Opened,
        to: SocketAddr,
    ) -> BoxFuture<'a, (ProbeOutcome, String)> {
        self.inner.offer_wrong_agent(of, to)
    }
    fn sweep(&self) -> BoxFuture<'_, Result<usize, String>> {
        self.inner.sweep()
    }
    fn pod_uids(&self) -> BoxFuture<'_, Result<BTreeSet<u32>, String>> {
        self.inner.pod_uids()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lines_that_are_objects_are_answers() {
        let out = "noise\n{\"probe\":\"ids\",\"uid\":1}\n[1]\n  {\"probe\":\"procs\"} \n{broken\n";
        let answers = answers_of(out);
        assert_eq!(answers.len(), 2);
        let run = ProbeRun {
            answers,
            ..ProbeRun::default()
        };
        assert_eq!(run.answer("ids", 0).unwrap()["uid"], 1);
        assert!(run.answer("ids", 1).is_none());
        assert!(run.answer("procs", 0).is_some());
    }
}
