//! A content pod (design §2), as a pure function of the backend's settings
//! and a plan. Nothing here asks the cluster anything.
//!
//! What the pod is, in short: a first container that copies the launcher
//! into the pod's shared directory, the agent, and the application, whose
//! first process is the launcher. All three run as the plan's user id with
//! the volume's group, under the restricted profile with a read-only root
//! file system. The AppArmor profile is set at pod level, and a `Localhost`
//! profile adds the node label of its loading step as a node selector
//! (C49). The pod never sets `shareProcessNamespace` (C49), `fsGroup` or
//! `fsGroupChangePolicy` (C56) or `hostUsers` (C57), and mounts no service
//! account token. Every directory of the volume is a mount of its own by
//! `subPath` (§5, C66 (6)), and every one the application has is also in
//! the agent's container, so that the agent can report it (C55). Which
//! directory a pod of which kind may have is §5's table, and the builder
//! refuses any other ([`Dir::mounted_by`]).
//!
//! What a pod cannot set: the mount options of the volume. `nosuid` and
//! `nodev` (and `vers=4.2,hard`) are options of the PersistentVolume, which
//! the chart makes (`storage.nfs.mountOptions`) or the operator does; a
//! pod's volume mount has no field for them. The Hub learns what a pod
//! really has from the agent's report of every mount at first contact, and
//! refuses or warns there (C54, C29).
//!
//! The agent is told to listen on `0.0.0.0`, which it reads as "every
//! address of the pod": it binds the IPv6 wildcard, which takes both
//! families where the node allows it, and the IPv4 wildcard only where
//! there is no IPv6 (`openseat_agent::agent`). So the same argument serves
//! an IPv4, a dual-stack and an IPv6-only cluster.
//!
//! Every field the API server would otherwise fill in, beside those Step 0
//! listed as defaulted (U-E6), is written out here, so that the admitted
//! pod can be compared field by field ([`super::compare`]).

use crate::remote::cluster::PodPlan;
use openseat_types::config::BackendConfig;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The label with the pod's kind.
pub const LABEL_KIND: &str = "openseat.io/kind";
/// The label with the space's id.
pub const LABEL_SPACE: &str = "openseat.io/space";
/// The label with the version's id.
pub const LABEL_VERSION: &str = "openseat.io/version";
/// The label the network rules select by (§4): `open` or `deny`.
pub const LABEL_NETWORK: &str = "openseat.io/network";
/// The annotation with the full spec hash, which is longer than a label's
/// value may be.
pub const ANNOTATION_SPEC_HASH: &str = "openseat.io/spec-hash";
/// The annotation with the instance's id.
pub const ANNOTATION_INSTANCE: &str = "openseat.io/instance";
/// The node label of the architecture (C41).
pub const NODE_ARCHITECTURE: &str = "kubernetes.io/arch";
/// The beginning of the node label that the loading step of an AppArmor
/// profile sets, followed by the profile's name; its value is
/// [`NODE_PROFILE_LOADED`] (C49).
pub const NODE_PROFILE_PREFIX: &str = "apparmor.openseat.io/";
pub const NODE_PROFILE_LOADED: &str = "loaded";
/// The value of `apparmor_profile` that names the runtime's own profile.
pub const RUNTIME_DEFAULT: &str = "runtime-default";

/// The names of the three containers and the three volumes.
pub const CONTAINER_LAUNCHER: &str = "launcher";
pub const CONTAINER_AGENT: &str = "agent";
pub const CONTAINER_APP: &str = "app";
pub const VOLUME_SHARED: &str = "shared";
pub const VOLUME_TMP: &str = "tmp";
pub const VOLUME_DATA: &str = "data";
/// The name of the agent's port, which the network rules name.
pub const PORT_AGENT: &str = "agent";

/// The address the agent is told to listen on. The agent reads it as
/// every address of the pod: the IPv6 wildcard, which takes IPv4 too where
/// the node allows it, and the IPv4 wildcard where there is no IPv6.
pub const LISTEN_EVERY_ADDRESS: &str = "0.0.0.0";

/// The agent's addition (C50): memory as request and limit, CPU as a
/// request only.
pub const AGENT_MEMORY: &str = "64Mi";
/// [`AGENT_MEMORY`] in bytes: what each pod counts in `max_memory` beside
/// its application's limit.
pub const AGENT_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
pub const AGENT_CPU_REQUEST: &str = "100m";
/// The node disk the agent's container may use: its own output only.
pub const AGENT_STORAGE: &str = "64Mi";
/// The pod's shared directory, in memory (§2 "Sizes").
pub const SHARED_SIZE: &str = "16Mi";
/// `/tmp`, on the node's disk (§2 "Sizes").
pub const TMP_SIZE: &str = "1Gi";
/// The largest pod object the Hub asks for (§2 "Sizes").
pub const POD_MAX_BYTES: usize = 1024 * 1024;

/// What a pod is for: the value of the label [`LABEL_KIND`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PodKind {
    Service,
    Build,
    Run,
    Check,
    Maintenance,
}

impl PodKind {
    pub fn label(self) -> &'static str {
        match self {
            PodKind::Service => "service",
            PodKind::Build => "build",
            PodKind::Run => "run",
            PodKind::Check => "check",
            PodKind::Maintenance => "maintenance",
        }
    }

    pub const ALL: [PodKind; 5] = [
        PodKind::Service,
        PodKind::Build,
        PodKind::Run,
        PodKind::Check,
        PodKind::Maintenance,
    ];
}

/// Which directory of §5's table a mount is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Bundle,
    /// A finished environment, read-only.
    Environment,
    /// An environment under its build name, read-write.
    EnvironmentBuild,
    SpaceData,
    InstanceLog,
    BuildLog,
    RunLog,
    RunWork,
    RunOutput,
}

impl Dir {
    /// §5's column "Mounted by": whether a pod of `kind` may have this
    /// directory.
    ///
    /// * a bundle and a space's data: service and run pods;
    /// * a finished environment: every kind; under its build name, the
    ///   build pod that makes it, and a maintenance pod;
    /// * a run's working copy and output: run pods;
    /// * a log: any kind's agent, a build's log in a build pod and a
    ///   run's in a run pod.
    ///
    /// A maintenance pod is §5's one exception: it is made to remove what
    /// the Hub cannot, or to do the finishing checks when the agent of a
    /// build or a run does not answer (C40, C30). So it has a space's
    /// data, a run's two directories, or an environment's build tree
    /// `envs/<key>.<claim>`, read-write: a file there that the Hub cannot
    /// remove is removed by it, and a build whose agent died is checked
    /// by it.
    pub fn mounted_by(self, kind: PodKind) -> bool {
        use PodKind::{Build, Maintenance, Run, Service};
        match self {
            Dir::Bundle => matches!(kind, Service | Run),
            Dir::Environment | Dir::InstanceLog => true,
            Dir::EnvironmentBuild => matches!(kind, Build | Maintenance),
            Dir::BuildLog => kind == Build,
            Dir::SpaceData => matches!(kind, Service | Run | Maintenance),
            Dir::RunLog => kind == Run,
            Dir::RunWork | Dir::RunOutput => matches!(kind, Run | Maintenance),
        }
    }
}

/// One directory of the shared volume in a pod (§5 "Sub-paths"). The
/// constructors give each kind of directory the sub-path the admission rule
/// admits and the rights the design gives it; nothing else can be made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    dir: Dir,
    sub_path: String,
    /// The names the sub-path was made of: each must be one path
    /// component as the admission rule reads `{name}`.
    names: Vec<String>,
    /// Where the directory is in the pod: the same path as in the Hub.
    path: PathBuf,
    writable: bool,
    agent_only: bool,
}

impl Mount {
    fn new(
        dir: Dir,
        sub_path: String,
        names: &[&str],
        path: &Path,
        writable: bool,
        agent_only: bool,
    ) -> Mount {
        Mount {
            dir,
            sub_path,
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            path: path.to_path_buf(),
            writable,
            agent_only,
        }
    }

    /// `bundles/<space>/<bundle>`: an unpacked bundle, read-only.
    pub fn bundle(space: &str, bundle: &str, path: &Path) -> Mount {
        let sub = format!("bundles/{space}/{bundle}");
        Mount::new(Dir::Bundle, sub, &[space, bundle], path, false, false)
    }

    /// `envs/<key>`: a finished environment, read-only.
    pub fn environment(key: &str, path: &Path) -> Mount {
        let sub = format!("envs/{key}");
        Mount::new(Dir::Environment, sub, &[key], path, false, false)
    }

    /// `envs/<key>.<claim>`: an environment under its build name,
    /// read-write. Only a build pod may have it, and a maintenance pod
    /// that removes or checks what the build left (§5).
    pub fn environment_build(key: &str, claim: &str, path: &Path) -> Mount {
        let sub = format!("envs/{key}.{claim}");
        Mount::new(Dir::EnvironmentBuild, sub, &[key, claim], path, true, false)
    }

    /// `spaces/<space>/data`: the space's data, read-write.
    pub fn space_data(space: &str, path: &Path) -> Mount {
        let sub = format!("spaces/{space}/data");
        Mount::new(Dir::SpaceData, sub, &[space], path, true, false)
    }

    /// `logs/instances/<instance>.log`: an instance's log, in the agent's
    /// container only.
    pub fn instance_log(instance: &str, path: &Path) -> Mount {
        let sub = format!("logs/instances/{instance}.log");
        Mount::new(Dir::InstanceLog, sub, &[instance], path, true, true)
    }

    /// `logs/builds/<name>`: a build's log, in the agent's container only.
    pub fn build_log(name: &str, path: &Path) -> Mount {
        let sub = format!("logs/builds/{name}");
        Mount::new(Dir::BuildLog, sub, &[name], path, true, true)
    }

    /// `logs/runs/<name>`: a run's log, in the agent's container only.
    pub fn run_log(name: &str, path: &Path) -> Mount {
        let sub = format!("logs/runs/{name}");
        Mount::new(Dir::RunLog, sub, &[name], path, true, true)
    }

    /// `runs/<run>/work`: a run's working copy, read-write.
    pub fn run_work(run: &str, path: &Path) -> Mount {
        let sub = format!("runs/{run}/work");
        Mount::new(Dir::RunWork, sub, &[run], path, true, false)
    }

    /// `runs/<run>/output`: a run's output, read-write.
    pub fn run_output(run: &str, path: &Path) -> Mount {
        let sub = format!("runs/{run}/output");
        Mount::new(Dir::RunOutput, sub, &[run], path, true, false)
    }

    /// The same directory in the agent's container only: a run's marks,
    /// which the application must not write (§5).
    #[must_use]
    pub fn for_agent_only(mut self) -> Mount {
        self.agent_only = true;
        self
    }

    pub fn dir(&self) -> Dir {
        self.dir
    }

    pub fn sub_path(&self) -> &str {
        &self.sub_path
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn writable(&self) -> bool {
        self.writable
    }

    pub fn agent_only(&self) -> bool {
        self.agent_only
    }
}

/// What a plan says of a pod beside what the remote kind's machine needs:
/// the part only a cluster of real pods uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Content {
    pub kind: PodKind,
    /// The space's and the version's ids, for the labels; empty where the
    /// pod has none (a check pod).
    pub space: String,
    pub version: String,
    /// Whether the pod may reach outside addresses: the label the network
    /// rules select by. A build, a check and a `deny` space have `false`.
    pub network_open: bool,
    /// The full spec hash, for the annotation.
    pub spec_hash: String,
    /// The application's image, by digest.
    pub image: String,
    /// The application's memory and CPU, as request and limit.
    pub memory_bytes: u64,
    pub cpu_millis: u64,
    /// The directories of the volume this pod needs.
    pub mounts: Vec<Mount>,
    /// A build's package proxy: the port the agent offers on loopback.
    pub proxy_port: Option<u16>,
    /// A run's backstop (C31, C36, C59): `activeDeadlineSeconds`, which
    /// the cluster counts from the kubelet's acceptance of the pod. The
    /// Hub's own clock is the rule; this ends a run whose Hub is gone.
    pub active_deadline_seconds: Option<u64>,
}

/// Where the programs are in the agent's image, and how the first
/// container copies the launcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageLayout {
    /// The agent's program.
    pub agent: String,
    /// The first container's command; the place in the shared directory
    /// the launcher is copied to is added as its last argument.
    pub copy_launcher: Vec<String>,
    /// The launcher's file name in the shared directory.
    pub launcher_name: String,
}

impl Default for ImageLayout {
    fn default() -> Self {
        ImageLayout {
            agent: "/usr/local/bin/openseat-agent".to_owned(),
            copy_launcher: vec![
                "/usr/local/bin/openseat-agent".to_owned(),
                "--copy-launcher".to_owned(),
            ],
            launcher_name: "openseat-launcher".to_owned(),
        }
    }
}

/// What every pod of one backend shares: the entry's keys and what the
/// Hub knows of its volume.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub namespace: String,
    pub volume_claim: String,
    pub agent_image: String,
    /// `amd64` or `arm64` (C41).
    pub architecture: String,
    /// The name of a `Localhost` profile, or [`RUNTIME_DEFAULT`] (C49).
    pub apparmor_profile: String,
    /// A CPU limit for the agent's container (C50), or none.
    pub agent_cpu_limit: Option<String>,
    pub image_pull_secrets: Vec<String>,
    /// The group the volume is set up for: the group every container runs
    /// as, and the pod's one supplementary group (§5).
    pub volume_group: u32,
    /// The operator's base pod definition (C16), read and parsed by the
    /// kind.
    pub base: Option<Value>,
    pub layout: ImageLayout,
    /// The agent's port.
    pub agent_port: u16,
    /// The cluster's name service as the pods use it, for a Hub outside
    /// (piece 6.4-G): the entry's `name_service`. A Hub inside reads its
    /// own pod's `resolv.conf` and has none here.
    pub name_service: Option<std::net::SocketAddr>,
    /// The ConfigMap of the epoch floor (piece 6.4-J, C96 (3)): the
    /// entry's `epoch_floor`. `None`: no fence at the API for this entry.
    pub epoch_floor: Option<String>,
    /// The relay a Hub outside dials the agents through (piece 6.4-E,
    /// C87): the entry's `relay_address`, with `agent_route = "relay"`.
    /// `None`: the direct route. The route is a setting of the entry that
    /// can change an answer of the probes, so it is part of their record
    /// (C46) and `check` names it.
    pub relay: Option<std::net::SocketAddr>,
    /// Seconds the launcher waits for the agent, and the agent for the
    /// launcher.
    pub launcher_wait: u32,
}

impl Settings {
    /// The settings of a `kubernetes` entry. The group of the volume and
    /// the base definition are not keys of the entry: the kind gives them.
    pub fn from_config(
        entry: &BackendConfig,
        volume_group: u32,
        base: Option<Value>,
    ) -> Result<Settings, PlanError> {
        let need = |key: &str, value: &Option<String>| {
            value
                .clone()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| PlanError(format!("the backend entry has no `{key}`")))
        };
        Ok(Settings {
            namespace: need("namespace", &entry.namespace)?,
            volume_claim: need("volume_claim", &entry.volume_claim)?,
            agent_image: need("agent_image", &entry.agent_image)?,
            architecture: need("architecture", &entry.architecture)?,
            apparmor_profile: entry.kubernetes_apparmor_profile().to_owned(),
            agent_cpu_limit: entry.agent_cpu_limit.clone(),
            image_pull_secrets: entry.image_pull_secrets.clone(),
            volume_group,
            base,
            layout: ImageLayout::default(),
            agent_port: openseat_agent::AGENT_PORT,
            name_service: entry.kubernetes_name_service(),
            epoch_floor: entry.epoch_floor.clone(),
            relay: entry.kubernetes_relay().map(|r| r.address),
            launcher_wait: 60,
        })
    }

    /// The node label a pod under this profile selects, if the profile is
    /// a `Localhost` one (C49).
    pub fn profile_node_label(&self) -> Option<String> {
        (self.apparmor_profile != RUNTIME_DEFAULT)
            .then(|| format!("{NODE_PROFILE_PREFIX}{}", self.apparmor_profile))
    }
}

/// Why a plan cannot become a pod. Nothing was asked of the cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanError(pub String);

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the pod cannot be planned: {}", self.0)
    }
}

impl std::error::Error for PlanError {}

fn refuse<T>(why: impl Into<String>) -> Result<T, PlanError> {
    Err(PlanError(why.into()))
}

/// One path component as the admission rule's `{name}` reads it: letters,
/// digits, `.`, `_` and `-`, starting with a letter or a digit.
pub fn is_name(component: &str) -> bool {
    component
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && component
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A label's value as the API takes it: at most 63 characters, letters,
/// digits, `.`, `_` and `-`, beginning and ending with a letter or digit.
fn is_label_value(value: &str) -> bool {
    value.len() <= 63
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && value
            .bytes()
            .next()
            .is_none_or(|b| b.is_ascii_alphanumeric())
        && value
            .bytes()
            .next_back()
            .is_none_or(|b| b.is_ascii_alphanumeric())
}

/// Whether `inner` is `outer` or lies beneath it.
fn beneath(inner: &str, outer: &str) -> bool {
    inner == outer
        || inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn clean_absolute(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    if !text.starts_with('/') || text.len() < 2 || text.ends_with('/') {
        return None;
    }
    text.split('/')
        .skip(1)
        .all(|c| !c.is_empty() && c != "." && c != "..")
        .then(|| text.to_owned())
}

/// The directory a program is in.
fn directory_of(program: &str) -> Option<String> {
    let (dir, _) = program.rsplit_once('/')?;
    (dir.starts_with('/') && dir.len() > 1).then(|| dir.to_owned())
}

/// The mounts of a plan, checked: each is a directory a pod of this kind
/// may have (§5's "Mounted by"), each sub-path has the form of §5's
/// table, each place in the pod is its own, and nothing lies beneath
/// another mount, writable or not (C29: the kubelet follows a link
/// there). No mount covers or lies inside the shared directory, `/tmp` or
/// the directory of the agent's own programs: a directory of the volume
/// there would put what content can write in the place of the agent, or
/// of the launcher the application starts with.
fn checked_mounts(settings: &Settings, content: &Content, shared: &str) -> Result<(), PlanError> {
    let mut places: Vec<(String, &str)> = vec![
        (shared.to_owned(), "the shared directory"),
        ("/tmp".to_owned(), "/tmp"),
    ];
    let programs =
        std::iter::once(&settings.layout.agent).chain(settings.layout.copy_launcher.first());
    for program in programs {
        let Some(dir) = directory_of(program) else {
            return refuse(format!(
                "the agent's program `{program}` is not in a directory of its own"
            ));
        };
        if !places.iter().any(|(p, _)| *p == dir) {
            places.push((dir, "the directory of the agent's programs"));
        }
    }
    for (index, mount) in content.mounts.iter().enumerate() {
        if !mount.dir.mounted_by(content.kind) {
            return refuse(format!(
                "`{}` is not a directory a {} pod mounts",
                mount.sub_path,
                content.kind.label()
            ));
        }
        if !mount.names.iter().all(|n| is_name(n)) {
            return refuse(format!(
                "`{}` is not a sub-path the volume's rule admits",
                mount.sub_path
            ));
        }
        for other in content.mounts.iter().skip(index + 1) {
            if beneath(&mount.sub_path, &other.sub_path)
                || beneath(&other.sub_path, &mount.sub_path)
            {
                return refuse(format!(
                    "`{}` and `{}` lie one beneath the other on the volume",
                    mount.sub_path, other.sub_path
                ));
            }
        }
        let Some(place) = clean_absolute(&mount.path) else {
            return refuse(format!(
                "`{}` is not a plain absolute path",
                mount.path.display()
            ));
        };
        for (taken, what) in &places {
            if beneath(&place, taken) || beneath(taken, &place) {
                return refuse(format!(
                    "`{place}` and {what} lie one beneath the other in the pod"
                ));
            }
        }
        places.push((place, "another mount"));
    }
    Ok(())
}

fn text(path: &Path, what: &str) -> Result<String, PlanError> {
    clean_absolute(path).ok_or_else(|| {
        PlanError(format!(
            "{what} `{}` is not a plain absolute path",
            path.display()
        ))
    })
}

/// The pod's security context: the plan's user, the volume's group, the
/// runtime's system-call filter and the configured AppArmor profile. No
/// `fsGroup` and no `fsGroupChangePolicy` (C56).
fn pod_security(settings: &Settings, uid: u32) -> Value {
    let profile = if settings.apparmor_profile == RUNTIME_DEFAULT {
        json!({ "type": "RuntimeDefault" })
    } else {
        json!({ "type": "Localhost", "localhostProfile": settings.apparmor_profile })
    };
    json!({
        "runAsNonRoot": true,
        "runAsUser": uid,
        "runAsGroup": settings.volume_group,
        "supplementalGroups": [settings.volume_group],
        "seccompProfile": { "type": "RuntimeDefault" },
        "appArmorProfile": profile,
    })
}

/// A container's security context: the rest of the restricted profile and
/// a read-only root file system.
fn container_security() -> Value {
    json!({
        "allowPrivilegeEscalation": false,
        "capabilities": { "drop": ["ALL"] },
        "readOnlyRootFilesystem": true,
    })
}

/// The agent's resources (C50): memory as request and limit, CPU as a
/// request, and a CPU limit only where the entry gives one.
fn agent_resources(settings: &Settings) -> Value {
    let mut limits = Map::new();
    limits.insert("memory".to_owned(), json!(AGENT_MEMORY));
    limits.insert("ephemeral-storage".to_owned(), json!(AGENT_STORAGE));
    if let Some(cpu) = &settings.agent_cpu_limit {
        limits.insert("cpu".to_owned(), json!(cpu));
    }
    json!({
        "requests": {
            "cpu": AGENT_CPU_REQUEST,
            "memory": AGENT_MEMORY,
            "ephemeral-storage": AGENT_STORAGE,
        },
        "limits": limits,
    })
}

fn claim_mount(mount: &Mount) -> Value {
    let mut m = Map::new();
    m.insert("name".to_owned(), json!(VOLUME_DATA));
    m.insert("mountPath".to_owned(), json!(mount.path));
    m.insert("subPath".to_owned(), json!(mount.sub_path));
    if !mount.writable {
        m.insert("readOnly".to_owned(), json!(true));
    }
    Value::Object(m)
}

/// The parts of a base definition the Hub starts from (C16): labels and
/// annotations of the operator's own, a priority class, a runtime class,
/// node selection and tolerations. Everything else in it is ignored:
/// containers, volumes, user ids, security settings, and with them
/// `shareProcessNamespace`, `hostUsers` and the host's namespaces.
const BASE_SPEC_FIELDS: [&str; 6] = [
    "priorityClassName",
    "runtimeClassName",
    "nodeSelector",
    "affinity",
    "tolerations",
    "schedulerName",
];

/// Whether a label, an annotation or a node selector of a base definition
/// is one the Hub keeps for itself, or one that would change what the pod
/// runs as.
fn reserved_key(key: &str) -> bool {
    key.starts_with("openseat.io/")
        || key.contains(".openseat.io/")
        || key.starts_with("container.apparmor.security.beta.kubernetes.io/")
        || key.starts_with("container.seccomp.security.alpha.kubernetes.io/")
        || key == "seccomp.security.alpha.kubernetes.io/pod"
        || key == NODE_ARCHITECTURE
}

fn base_strings(base: Option<&Value>, pointer: &str) -> BTreeMap<String, String> {
    base.and_then(|b| b.pointer(pointer))
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(k, _)| !reserved_key(k))
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// The pod of a plan, as the object the create call sends. `plan.name`,
/// `plan.labels`, `plan.nonce`, `plan.installation` and
/// `plan.authorities` are the machine's; `plan.content` is the kind's.
///
/// The pod's shared directory is mounted at `plan.run_dir`, and the
/// application's socket must be inside it. `plan.log_dir` is the agent's
/// log directory, and must be one of the mounts if any mount is a log.
pub fn build(settings: &Settings, plan: &PodPlan) -> Result<Value, PlanError> {
    let Some(content) = plan.content.as_deref() else {
        return refuse("the plan does not say what the pod holds");
    };
    if plan.name.is_empty() || plan.name.len() > 63 {
        return refuse("the pod's name is empty or longer than 63 characters");
    }
    if plan.command.is_empty() {
        return refuse("the command is empty");
    }
    if content.image.is_empty() {
        return refuse("the application has no image");
    }
    if content.memory_bytes == 0 || content.cpu_millis == 0 {
        return refuse("the application's memory and CPU must be more than 0");
    }
    let shared = text(&plan.run_dir, "the shared directory")?;
    let app_socket = text(&plan.app_socket, "the application's socket")?;
    if !beneath(&app_socket, &shared) || app_socket == shared {
        return refuse("the application's socket is not in the shared directory");
    }
    // The application's Hub socket, which the agent offers when the Hub
    // asks for it with the environment (C22): `hub.sock` beside the
    // agent's own socket in the shared directory, and only for an
    // instance or a run. Nothing of it is in the pod's arguments, so that
    // an agent of an earlier release runs the pod without one.
    if let Some(path) = &plan.hub_socket {
        let path = text(path, "the Hub socket")?;
        let place = format!("{shared}/{}", crate::remote::hub_socket::HUB_SOCKET_FILE);
        if path != place || app_socket == place {
            return refuse("the Hub socket is not `hub.sock` in the shared directory");
        }
        if !matches!(content.kind, PodKind::Service | PodKind::Run) {
            return refuse("only the pod of an instance or a run has a Hub socket");
        }
    }
    let workdir = text(&plan.workdir, "the working directory")?;
    checked_mounts(settings, content, &shared)?;
    let log_dir = if content
        .mounts
        .iter()
        .any(|m| m.sub_path.starts_with("logs/"))
    {
        let dir = text(&plan.log_dir, "the log directory")?;
        if !content
            .mounts
            .iter()
            .any(|m| m.sub_path.starts_with("logs/") && m.path == plan.log_dir)
        {
            return refuse("the log directory is not one of the pod's mounts");
        }
        Some(dir)
    } else {
        None
    };

    // Labels: the operator's first, then the Hub's, which win.
    let mut labels = base_strings(settings.base.as_ref(), "/metadata/labels");
    labels.extend(plan.labels.clone());
    labels.insert(LABEL_KIND.to_owned(), content.kind.label().to_owned());
    if !content.space.is_empty() {
        labels.insert(LABEL_SPACE.to_owned(), content.space.clone());
    }
    if !content.version.is_empty() {
        labels.insert(LABEL_VERSION.to_owned(), content.version.clone());
    }
    let network = if content.network_open { "open" } else { "deny" };
    labels.insert(LABEL_NETWORK.to_owned(), network.to_owned());
    if let Some((key, value)) = labels.iter().find(|(_, v)| !is_label_value(v)) {
        return refuse(format!(
            "`{value}` cannot be the value of the label `{key}`"
        ));
    }
    let mut annotations = base_strings(settings.base.as_ref(), "/metadata/annotations");
    annotations.insert(ANNOTATION_SPEC_HASH.to_owned(), content.spec_hash.clone());
    annotations.insert(ANNOTATION_INSTANCE.to_owned(), plan.instance_id.clone());

    let launcher = format!("{shared}/{}", settings.layout.launcher_name);
    let launcher_socket = format!("{shared}/agent.sock");
    let shared_mount = json!({ "name": VOLUME_SHARED, "mountPath": shared });

    // The first container: the launcher into the shared directory.
    let mut copy = settings.layout.copy_launcher.clone();
    copy.push(launcher.clone());
    let first = json!({
        "name": CONTAINER_LAUNCHER,
        "image": settings.agent_image,
        "imagePullPolicy": "IfNotPresent",
        "command": copy,
        "securityContext": container_security(),
        "resources": agent_resources(settings),
        "volumeMounts": [shared_mount],
    });

    // The agent: its start arguments, none of them secret.
    let mut args: Vec<String> = vec![
        "--instance".to_owned(),
        plan.instance_id.clone(),
        "--nonce".to_owned(),
        plan.nonce.clone(),
        "--installation".to_owned(),
        plan.installation.clone(),
    ];
    for pem in &plan.authorities {
        args.push(AUTHORITY_ARGUMENT.to_owned());
        args.push(pem.clone());
    }
    // `0.0.0.0` is the agent's word for every address of the pod, of
    // both families (see the module's text).
    args.extend([
        "--listen".to_owned(),
        format!("{LISTEN_EVERY_ADDRESS}:{}", settings.agent_port),
        "--app-socket".to_owned(),
        app_socket,
        "--launcher-socket".to_owned(),
        launcher_socket.clone(),
        "--launcher-timeout".to_owned(),
        settings.launcher_wait.to_string(),
    ]);
    if let Some(dir) = log_dir {
        args.extend(["--log-dir".to_owned(), dir]);
    }
    if let Some(port) = content.proxy_port {
        args.extend(["--proxy-port".to_owned(), port.to_string()]);
    }
    // Every directory of the application is also the agent's (C55), with
    // the same rights; the agent's own come after.
    let mut agent_mounts = vec![shared_mount.clone()];
    agent_mounts.extend(content.mounts.iter().map(claim_mount));
    let agent = json!({
        "name": CONTAINER_AGENT,
        "image": settings.agent_image,
        "imagePullPolicy": "IfNotPresent",
        "command": [settings.layout.agent],
        "args": args,
        "ports": [{
            "name": PORT_AGENT,
            "containerPort": settings.agent_port,
            "protocol": "TCP",
        }],
        "securityContext": container_security(),
        "resources": agent_resources(settings),
        "volumeMounts": agent_mounts,
    });

    // The application: its first process is the launcher.
    let mut command = vec![
        launcher,
        "exec".to_owned(),
        "--socket".to_owned(),
        launcher_socket,
        "--agent-wait".to_owned(),
        settings.launcher_wait.to_string(),
        "--".to_owned(),
    ];
    command.extend(plan.command.iter().cloned());
    let mut app_mounts = vec![
        shared_mount,
        json!({ "name": VOLUME_TMP, "mountPath": "/tmp" }),
    ];
    app_mounts.extend(
        content
            .mounts
            .iter()
            .filter(|m| !m.agent_only)
            .map(claim_mount),
    );
    let app_sizes = json!({
        "cpu": format!("{}m", content.cpu_millis),
        "memory": content.memory_bytes.to_string(),
        "ephemeral-storage": TMP_SIZE,
    });
    let app = json!({
        "name": CONTAINER_APP,
        "image": content.image,
        "imagePullPolicy": "IfNotPresent",
        "command": command,
        "workingDir": workdir,
        "securityContext": container_security(),
        "resources": { "requests": app_sizes, "limits": app_sizes },
        "volumeMounts": app_mounts,
    });

    let mut volumes = vec![
        json!({
            "name": VOLUME_SHARED,
            "emptyDir": { "medium": "Memory", "sizeLimit": SHARED_SIZE },
        }),
        json!({ "name": VOLUME_TMP, "emptyDir": { "sizeLimit": TMP_SIZE } }),
    ];
    if !content.mounts.is_empty() {
        volumes.push(json!({
            "name": VOLUME_DATA,
            "persistentVolumeClaim": { "claimName": settings.volume_claim },
        }));
    }

    // The spec: the operator's parts first, then the Hub's, which win.
    let mut spec = Map::new();
    if let Some(base) = settings.base.as_ref().and_then(|b| b.get("spec")) {
        for field in BASE_SPEC_FIELDS {
            if let Some(value) = base.get(field).filter(|v| !v.is_null()) {
                spec.insert(field.to_owned(), value.clone());
            }
        }
    }
    let mut selector = base_strings(settings.base.as_ref(), "/spec/nodeSelector");
    selector.insert(NODE_ARCHITECTURE.to_owned(), settings.architecture.clone());
    if let Some(label) = settings.profile_node_label() {
        selector.insert(label, NODE_PROFILE_LOADED.to_owned());
    }
    spec.insert("nodeSelector".to_owned(), json!(selector));
    spec.insert("restartPolicy".to_owned(), json!("Never"));
    if let Some(seconds) = content.active_deadline_seconds {
        spec.insert("activeDeadlineSeconds".to_owned(), json!(seconds.max(1)));
    }
    spec.insert("automountServiceAccountToken".to_owned(), json!(false));
    spec.insert("enableServiceLinks".to_owned(), json!(false));
    spec.insert(
        "securityContext".to_owned(),
        pod_security(settings, plan.uid),
    );
    if !settings.image_pull_secrets.is_empty() {
        let secrets: Vec<Value> = settings
            .image_pull_secrets
            .iter()
            .map(|name| json!({ "name": name }))
            .collect();
        spec.insert("imagePullSecrets".to_owned(), json!(secrets));
    }
    spec.insert("initContainers".to_owned(), json!([first]));
    spec.insert("containers".to_owned(), json!([agent, app]));
    spec.insert("volumes".to_owned(), json!(volumes));

    let pod = json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": plan.name,
            "namespace": settings.namespace,
            "labels": labels,
            "annotations": annotations,
        },
        "spec": spec,
    });
    let size = serde_json::to_vec(&pod).map_or(usize::MAX, |b| b.len());
    if size > POD_MAX_BYTES {
        return refuse(format!(
            "the pod's definition is {size} bytes, more than {POD_MAX_BYTES}"
        ));
    }
    Ok(pod)
}

/// The agent's argument that carries an authority certificate. A pod has
/// those of its creation for as long as it lives, and so has the object
/// its row keeps: the Hub's authorities may be rotated since, which the
/// agent's `report` shows and these arguments never do.
pub const AUTHORITY_ARGUMENT: &str = "--authority";
