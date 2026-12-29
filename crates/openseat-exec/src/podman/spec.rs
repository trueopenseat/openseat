//! The body of the call that makes a container (C93, §3 "The create
//! call").
//!
//! The body is the container's whole sandbox. Every field of §3's table is
//! set here, for every role, to the value the table gives. So is every
//! field the runtime user's or the host's `containers.conf` could
//! otherwise decide, that matters for the sandbox or for what content
//! sees, and that an explicit value overrides in Podman 4.9 (C112(4),
//! C113(2)): the namespaces, the OCI runtime, cgroups, devices,
//! privilege, the restart policy, `/dev/shm`, the DNS search list, added
//! hosts, the OOM score and the limits on open files and processes.
//! [`FIELDS`] lists the fields a body holds, and a body holds exactly
//! those. `idmappings` stays absent: the rootless user's own mapping is
//! used, with `userns` pinned to it (`host`).
//!
//! Some of what `containers.conf` decides cannot be overridden by any
//! value of the body (C113(1), (3)). In Podman 4.9:
//!
//! *   `sysctl` and `annotations` are merged with the file's key by key;
//!     the body can change a key but not remove one the file adds.
//! *   An empty `timezone` takes the file's `tz`; any other value makes
//!     Podman rewrite the image's `/etc/localtime` from the host's zone
//!     files, so no value means "none".
//! *   An empty `apparmor_profile` or `selinux_opts` takes the file's
//!     profile or labelling; the right value depends on the host. (A
//!     rootless Podman never applies an AppArmor profile at all.)
//! *   `devices` and `volumes` of the file are added to the body's.
//!
//! The set-up writes the only file Podman reads (piece 4.3-E), and
//! [`crate::podman::drift::differences`] compares what the runtime made
//! with the plan before the start (piece 4.3-F).
//!
//! [`check`] refuses a plan before any body is made:
//!
//! *   the name, the image id (never a name), the user and capabilities of
//!     the role, a network only for the roles that may have one;
//! *   mounts as §3's mount table and C91 give them ([`place_of`]): the
//!     source equals the target; the source lies in one of the kind's
//!     trees ([`DATA_ROOT`], [`RUN_ROOT`]) at a place the table names;
//!     read-only where the table says read-only; no target on, over or
//!     under another mount, the shim or `/tmp`; a category directory
//!     ([`Category`]) only for maintenance (C116(2)). This check reads the
//!     paths as text and opens nothing (see "The mount check is lexical"
//!     below);
//! *   labels under `openseat.`, with `openseat.hub`;
//! *   total sizes ([`MAX_COMMAND_BYTES`] and the others), so that every
//!     container the Hub may make stays small in the runtime's answers.
//!
//! What comes from elsewhere (names, paths, the image's id, labels, the
//! image's `PATH` and `LANG`, the shim's arguments) is checked first and
//! then placed as a JSON value of its own. Nothing is ever formatted into
//! JSON text or into an option string, so no value can add a field, a
//! mount, a device, a capability or an option. The only option strings
//! made from a number are the user (`<uid>:<gid>`) and the size of `/tmp`
//! (`size=<bytes>`).
//!
//! # The mount check is lexical
//!
//! [`place_of`] and the nesting rules read a path as text. Podman and
//! crun follow symbolic links: on the host in a bind's source, and in the
//! image's root along a target. So the check holds only as far as every
//! component it admits is a directory nobody but the runtime user and
//! root can change:
//!
//! *   On the host, every component of an admitted source down to the
//!     place itself is a directory of the kind's trees (C89), made by the
//!     set-up or by maintenance, which content cannot rename or replace.
//!     What lies below a place (a space's data, a run's working copy, a
//!     bundle, an environment) is content's, and no source may reach
//!     below a place: [`Place::DataTree`] admits only
//!     `data/bundles/<space>` and `data/runs/<run>`, whose entries are the
//!     runtime user's. This holds only if maintenance (piece 4.3-M) makes
//!     `bundles/<space>` and `runs/<run>` the runtime user's, with only
//!     `work` and `output` the space's: if `runs/<run>` were the space's,
//!     content could replace `work` with a link.
//! *   In the container, a target equals its source, so it lies under
//!     `/var/lib/openseat-podman` or `/run/openseat-ctr` in the image's
//!     root. An image may hold a link there, and crun follows it within
//!     the root: a bind can then land elsewhere inside that container,
//!     the directory that holds the shim included. Podman orders mounts
//!     by the depth of the target as written, so such a bind is made
//!     after the shim's and hides it: the container would run what that
//!     mount holds at the shim's path (content's file) in its place. Nothing
//!     outside that container is reached, and its sandbox (namespaces,
//!     no capability, the filter, the limits) is unchanged; what is lost
//!     is the shim's own work. Only an image the operator configured can
//!     hold such a link (C81: nothing is pulled). Inspect reports targets
//!     as written, so [`crate::podman::drift`] cannot see it either; see
//!     `docs/security-review.md`, "The `podman` mount check is lexical",
//!     for what would close it.
//!
//! A container of a role for which [`masks_roots`] holds (every role,
//! since piece 4.3-F) has each root of [`ROOTS`] covered first by a fresh,
//! empty, read-only memory file system ([`root_mask`], C116(1)): a link
//! the image holds below a root is then hidden before any bind beneath it
//! is made. A link at a root's own place or at one of its parents is not.
//!
//! # Volumes (GX-27)
//!
//! A volume of a galaxy is the one mount whose target is not its source:
//! `<volumes_dir>/podman/<backend>/<volume>` on the host is at
//! `/mnt/<name>` in an instance or a run. Its rule is stricter instead:
//! the source is computed here, from the id of a volume of the plan
//! ([`Volumes`]) and the directory of the entry's volumes, and compared
//! whole; the target is the one of that id, checked by the rule of the
//! types crate; the mount is as writable as the plan says; and nothing else
//! is ever mounted at or under [`VOLUMES_MOUNT`]. The directory of the
//! volumes and every directory above it belong to root or to the runtime
//! user, so no content can put a link into the path.
//!
//! A container with volumes has [`VOLUMES_MOUNT`] covered by a mask as the
//! roots are, before a volume is mounted beneath it: what the image holds
//! there, a link or a file at the volume's place too, is hidden, and the
//! volume lands where the plan says. As for the roots, a link that the
//! image has in place of `/mnt` itself is followed within the image's root.
//! The mask then covers the directory that the link names, which the
//! programs of the image may need, and the volume is in it: with a link to
//! `/run`, `/mnt/shared` is `/run/shared`. Nothing outside the container is
//! reached. That the volume does not then lie over the Hub's own things,
//! whose names begin with `openseat` or are `shim`, is the rule of the types
//! crate: no component of a target is such a name.
//!
//! Such a container has the groups of its volumes besides its own
//! (`groups`), as numbers, and never one of the image's `/etc/group`:
//! the user is written as `<uid>:<gid>`, with which Podman looks up no
//! group of a user. It does look for a line of that file whose *name* is
//! the number asked for, and would then give the group of that line; so
//! the shim compares the groups that it has with those of the plan before
//! it starts anything (its `--groups`, which [`check`] requires), and its
//! user and group too (`--as`).
//!
//! A container without volumes has exactly the body that it had before
//! there were volumes.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use openseat_types::id::VolumeId;
use openseat_types::spec::VolumeMount;
use serde_json::{Map, Value, json};

/// Where the package installs the shim, and where every container sees it.
pub const SHIM_PATH: &str = "/usr/lib/openseat/shim";

/// The Hub's system-call filter (C101), read by the runtime.
pub const SECCOMP_PATH: &str = "/usr/lib/openseat/seccomp.json";

/// The kind's tree of data (C89): `data`, `transfer` and `logs` under it.
/// Piece 4.3-E's `openseat_types::podman::DATA_ROOT` names the same path;
/// the kind should pass that one once both are merged.
pub const DATA_ROOT: &str = "/var/lib/openseat-podman";

/// The kind's tree of runtime directories (C89): `i`, `h` and `b` under
/// it. The same as 4.3-E's `RUN_ROOT`.
pub const RUN_ROOT: &str = "/run/openseat-ctr";

/// Where a maintenance container sees the directory of the entry's volumes:
/// under a masked root, whatever the directory's place on the host is.
pub const VOLUMES_DIR: &str = "/var/lib/openseat-podman/volumes";

/// The directory every volume is mounted beneath in an instance or a run.
pub const VOLUMES_MOUNT: &str = "/mnt";

/// The address pasta forwards DNS from, as on the `systemd` kind (C92).
pub const DNS_ADDRESS: &str = "169.254.1.1";

/// pasta's options for an allowed network: no port of the host or of the
/// container forwarded either way, no mapping of the gateway to the host,
/// DNS forwarded from [`DNS_ADDRESS`] (C92, the helper's options).
pub const PASTA_OPTIONS: [&str; 11] = [
    "-t",
    "none",
    "-u",
    "none",
    "-T",
    "none",
    "-U",
    "none",
    "--no-map-gw",
    "--dns-forward",
    DNS_ADDRESS,
];

/// The capabilities a maintenance container is given back after every one
/// is dropped (C76, F8). No other role is given any.
pub const MAINT_CAPABILITIES: [&str; 4] = ["CHOWN", "DAC_OVERRIDE", "FOWNER", "FSETID"];

/// The CPU period the quota is given against, in microseconds.
pub const CPU_PERIOD: u64 = 100_000;

/// The OCI runtime every container runs under: the one Step 0 and Step 0b
/// ran (crun 1.14), whose AppArmor profile AA1 rests on.
pub const OCI_RUNTIME: &str = "crun";

/// `/dev/shm`'s size, in bytes, as the recorded instance had it.
pub const SHM_BYTES: u64 = 65_536_000;

/// The OOM score every container is given (`oom_score_adj`): content is
/// ended before the runtime's own processes (its service, conmon, pasta)
/// when the host runs out of memory. A rootless Podman raises a lower
/// value to its own score; 500 is above the usual score of a user's
/// services, so it is normally kept. Without a value in the body,
/// `containers.conf`'s `oom_score_adj` applies.
pub const OOM_SCORE_ADJ: i32 = 500;

/// The limits on open files and processes every container is given:
/// `RLIMIT_NOFILE` and `RLIMIT_NPROC`, soft and hard at the runtime
/// service's own hard limit, which the set-up's unit decides (4.3-E).
/// Rootless Podman 4.9 reads the value -1 (sent as this number, which Go
/// reads into an `int64` as -1) as "the service's own hard limit"; an
/// explicit limit replaces `containers.conf`'s `default_ulimits` of the
/// same name. A fixed number could exceed the service's hard limit, and
/// the start would then fail. The control group's `pids` limit stays the
/// bound on processes.
pub const RLIMIT_SERVICE_MAX: u64 = u64::MAX;

/// The limits the body sets, by the names Podman's `r_limits` takes.
pub const RLIMITS: [&str; 2] = ["nofile", "nproc"];

/// The prefix of every label of the Hub's (C93).
pub const LABEL_PREFIX: &str = "openseat.";

/// The label that holds the role; set from [`ContainerPlan::role`] only.
pub const ROLE_LABEL: &str = "openseat.role";

/// The label that holds the Hub's installation id; every plan must give it.
pub const HUB_LABEL: &str = "openseat.hub";

/// The label of a maintenance or probe container that names the object
/// that made it: the process's id and start time, and a random part
/// (C134(4)). Another object removes it only once that process is gone.
pub const MAKER_LABEL: &str = "openseat.maker";

// ---- Total sizes ----------------------------------------------------
//
// The runtime keeps a container's command, labels and mounts and returns
// them for every container in `list` (`GET /containers/json`), one answer
// for all of the Hub's containers. Each size below is measured as Go's
// JSON writes it ([`go_json_len`]: `<`, `>`, `&` and control characters
// take 6 bytes), so it bounds what the runtime sends back, not only what
// the Hub sends.
//
// One container in `list`:
//
// *   its command, at most 8 KiB;
// *   its labels: the Hub's, at most 4 KiB as keys and values, plus 130
//     bytes of `:`, `,` and braces for 64 of them; and the image's, which
//     Podman copies into every container made from the image, at most
//     [`MAX_IMAGE_LABEL_BYTES`], 16 KiB, as [`labels_len`] counts them
//     (C113(4); the image is refused when it is admitted, `api::check_image`);
// *   the destinations of its mounts: the plan's mounts take at most 8 KiB
//     for sources and targets together, and the targets alone at most
//     4 KiB; the shim, `/tmp`, the masks ([`ROOTS`], [`VOLUMES_MOUNT`])
//     and the commas add less than 200 bytes;
// *   the fields of fixed size or bounded by the runtime (the ids, the name
//     of at most 253 bytes, the image's name, the state, the times): 560
//     bytes in the recorded answer, counted as 2 KiB with the 200 above.
//
// That is 34,946 bytes, so one container is at most [`MAX_LISTED_BYTES`],
// 35 KiB, and `list`'s own cap of 32 MiB (`api::MAX_LIST_BODY`) holds
// [`MAX_LISTED_CONTAINERS`], 936 of them. What the Hub may have at once is
// `limits.host_instances` (200 by default) instances,
// `limits.concurrent_runs` (4) runs, `builds.concurrent` (2) builds, a few
// maintenance, probe and self-test containers, and the stopped ones
// housekeeping has not yet removed. The configuration must keep all of
// those under 936 (C116(3), piece 4.3-D).
//
// One container's `inspect` holds more of the same: the command twice
// (`Args` and `Config.Cmd`), the labels, the environment with `HOME` (the
// working directory, at most 4,095 bytes), every mount's source and target
// twice (`Mounts` and `HostConfig.Binds`) with up to 256 bytes of fixed
// fields each, and the fields of fixed size (about 10 KiB recorded,
// counted as 64 KiB). [`MAX_INSPECTED_BYTES`] bounds that, well under
// `api::MAX_BODY`.

/// The command (the shim's arguments), as a JSON array.
pub const MAX_COMMAND_BYTES: usize = 8 * 1024;
/// The labels, the role's included, as a JSON object.
pub const MAX_LABEL_BYTES: usize = 4 * 1024;
/// The environment's `PATH` and `LANG`, as a JSON object; `HOME`, the
/// working directory or `/root` ([`home_of`]), is counted with the
/// working directory's path.
pub const MAX_ENV_BYTES: usize = 4 * 1024;
/// The plan's mounts: every source and target, as JSON strings.
pub const MAX_MOUNT_BYTES: usize = 8 * 1024;
/// The targets of the plan's mounts alone, as JSON strings.
pub const MAX_TARGET_BYTES: usize = MAX_MOUNT_BYTES / 2;
/// The whole body, as the Hub sends it.
pub const MAX_BODY_BYTES: usize = 32 * 1024;
/// An image's labels, as [`labels_len`] counts them (C113(4)).
pub const MAX_IMAGE_LABEL_BYTES: usize = 16 * 1024;
/// One container in `list`, at most (see above).
pub const MAX_LISTED_BYTES: usize = 35 * 1024;
/// How many containers fit in `list`'s cap.
pub const MAX_LISTED_CONTAINERS: usize = 936;
/// One container's `inspect`, at most (see above).
pub const MAX_INSPECTED_BYTES: usize = 256 * 1024;

/// The `:`, `,` and braces of the Hub's labels as JSON, at most.
const LABEL_PUNCTUATION: usize = 2 + 2 * MAX_LABELS;
/// Each mount's fixed fields in `inspect`, at most.
const INSPECT_MOUNT_FIXED: usize = 256;

const _: () = assert!(
    MAX_COMMAND_BYTES
        + MAX_LABEL_BYTES
        + LABEL_PUNCTUATION
        + MAX_IMAGE_LABEL_BYTES
        + MAX_TARGET_BYTES
        + 2 * 1024
        <= MAX_LISTED_BYTES
);
const _: () = assert!(MAX_LISTED_BYTES * MAX_LISTED_CONTAINERS <= super::api::MAX_LIST_BODY);
const _: () = assert!(MAX_LISTED_BYTES * (MAX_LISTED_CONTAINERS + 1) > super::api::MAX_LIST_BODY);
const _: () = assert!(
    2 * MAX_COMMAND_BYTES
        + MAX_LABEL_BYTES
        + LABEL_PUNCTUATION
        + MAX_IMAGE_LABEL_BYTES
        + MAX_ENV_BYTES
        + MAX_PATH
        + 2 * MAX_MOUNT_BYTES
        + 2 * (MAX_MOUNTS + 3 + ROOTS.len()) * INSPECT_MOUNT_FIXED
        + 64 * 1024
        <= MAX_INSPECTED_BYTES
);
const _: () = assert!(MAX_INSPECTED_BYTES <= super::api::MAX_BODY);

/// The field that only the body of a container with volumes holds.
pub const VOLUME_FIELDS: &[&str] = &["groups"];

/// The fields a create body holds: every one of them, and no other but
/// [`VOLUME_FIELDS`].
pub const FIELDS: &[&str] = &[
    "name",
    "image",
    "entrypoint",
    "command",
    "unsetenvall",
    "env",
    "env_host",
    "httpproxy",
    "user",
    "work_dir",
    "cap_drop",
    "cap_add",
    "privileged",
    "no_new_privileges",
    "seccomp_policy",
    "seccomp_profile_path",
    "oci_runtime",
    "read_only_filesystem",
    "read_only_tmpfs",
    "umask",
    "userns",
    "pidns",
    "ipcns",
    "utsns",
    "cgroupns",
    "cgroups_mode",
    "devices",
    "shm_size",
    "oom_score_adj",
    "r_limits",
    "netns",
    "network_options",
    "dns_server",
    "dns_search",
    "hostadd",
    "use_image_hosts",
    "use_image_resolve_conf",
    "publish_image_ports",
    "portmappings",
    "expose",
    "image_volume_mode",
    "healthconfig",
    "systemd",
    "init",
    "terminal",
    "stdin",
    "resource_limits",
    "log_configuration",
    "labels",
    "mounts",
    "stop_signal",
    "stop_timeout",
    "restart_policy",
    "remove",
];

/// What a container is for. It decides the shim's mode, the user, the
/// capabilities, the mounts and whether a network is allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Instance,
    Run,
    Build,
    Maint,
    Probe,
    SelfTest,
}

impl Role {
    /// Every role.
    pub const ALL: [Role; 6] = [
        Role::Instance,
        Role::Run,
        Role::Build,
        Role::Maint,
        Role::Probe,
        Role::SelfTest,
    ];

    /// The value of the label [`ROLE_LABEL`].
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Instance => "instance",
            Role::Run => "run",
            Role::Build => "build",
            Role::Maint => "maint",
            Role::Probe => "probe",
            Role::SelfTest => "selftest",
        }
    }

    /// The shim's mode, its first argument.
    pub fn shim_mode(self) -> &'static str {
        match self {
            Role::Instance | Role::Run => "exec",
            Role::Build => "relay",
            Role::Maint => "maint",
            Role::Probe => "probe",
            Role::SelfTest => "selftest",
        }
    }

    /// Whether a container of this role may have an allowed network:
    /// instances and runs by their space's setting, and probes, which
    /// try what an allowed network reaches (C92). Builds, maintenance and
    /// the self-test never do.
    pub fn may_have_network(self) -> bool {
        matches!(self, Role::Instance | Role::Run | Role::Probe)
    }
}

/// The image's own `PATH` and `LANG`, as its recorded configuration has
/// them; nothing else of its environment is in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageEnv {
    pub path: String,
    pub lang: Option<String>,
}

/// One bind mount. The target must equal the source (§3 "Paths": each
/// mount is at the same path inside as outside), but for a volume's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub source: PathBuf,
    pub target: PathBuf,
    pub writable: bool,
}

/// A volume of the plan: the one mount whose target is not its source
/// (GX-27).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedVolume {
    pub id: VolumeId,
    /// `/mnt/<name>`.
    pub target: PathBuf,
    pub read_only: bool,
    /// The container-side id of the volume's group.
    pub group: u32,
}

/// The volumes of a plan. Empty for a container that has none; for
/// maintenance on volumes, only `root` is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Volumes {
    /// `<volumes_dir>/podman/<backend>` on the host.
    pub root: PathBuf,
    pub volumes: Vec<PlannedVolume>,
}

impl Volumes {
    /// Where the volume `id` is on the host.
    pub fn source(&self, id: VolumeId) -> PathBuf {
        self.root.join(id.to_string())
    }

    /// The mounts of the volumes: what the plan's `mounts` hold for them.
    pub fn mounts(&self) -> impl Iterator<Item = Mount> + '_ {
        self.volumes.iter().map(|volume| Mount {
            source: self.source(volume.id),
            target: volume.target.clone(),
            writable: !volume.read_only,
        })
    }

    /// The groups the container has for its volumes, sorted, each once.
    pub fn groups(&self) -> Vec<u32> {
        let mut groups: Vec<u32> = self.volumes.iter().map(|v| v.group).collect();
        groups.sort_unstable();
        groups.dedup();
        groups
    }

    /// The groups as the shim's `--groups` takes them.
    pub fn groups_arg(&self) -> String {
        let groups: Vec<String> = self.groups().iter().map(u32::to_string).collect();
        groups.join(",")
    }
}

/// A user and a group as a container's body and the shim's `--as` have them.
pub fn user_arg((uid, gid): (u32, u32)) -> String {
    format!("{uid}:{gid}")
}

/// The mask the container starts with: files of a container that may write
/// into a volume are its group's too (GX-27); of any other, its own alone.
/// It has no effect on the app: the shim starts the command with its own
/// `WORKLOAD_MASK`, `0007`, whatever stands here (C95).
pub fn umask_of(plan: &ContainerPlan) -> &'static str {
    if plan.volumes.volumes.iter().any(|v| !v.read_only) {
        "0007"
    } else {
        "0077"
    }
}

/// The kernel's limits of the container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Memory, and memory with swap: no swap.
    pub memory_bytes: u64,
    /// Microseconds of CPU per [`CPU_PERIOD`].
    pub cpu_quota: u64,
    pub pids: u64,
}

impl Limits {
    /// The limits of a spec: `cpu` in CPUs, so `1.5` is a quota of 150,000
    /// per period.
    pub fn from_spec(limits: &openseat_types::spec::Limits) -> Limits {
        let quota = (limits.cpu * CPU_PERIOD as f64).round();
        Limits {
            memory_bytes: limits.memory.as_bytes(),
            cpu_quota: if quota.is_finite() && quota > 0.0 {
                quota as u64
            } else {
                0
            },
            pids: u64::from(limits.pids),
        }
    }
}

/// Whether the container has a network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Net {
    /// Loopback only (`deny`, builds, maintenance, probes of `deny`).
    None,
    /// pasta, with [`PASTA_OPTIONS`] and DNS from [`DNS_ADDRESS`].
    Pasta,
}

/// Everything that differs between two containers. The rest of the body
/// is fixed by [`create_body`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerPlan {
    pub role: Role,
    /// `openseat-<instance id>` or `openseat-<role>-<id>`.
    pub name: String,
    /// The image's id (64 hexadecimal digits), never a name (C13, C81).
    pub image_id: String,
    /// Container-side user and group: the space's, a build's, or `0:0`
    /// for maintenance.
    pub user: (u32, u32),
    pub work_dir: PathBuf,
    pub image_env: ImageEnv,
    /// The mounts of §3 "Mounts of each container", without the shim and
    /// `/tmp`, which every container has.
    pub mounts: Vec<Mount>,
    /// The volumes among `mounts` (GX-27): each has its mount there.
    pub volumes: Volumes,
    /// The size of the memory-backed `/tmp`.
    pub tmp_bytes: u64,
    pub limits: Limits,
    pub network: Net,
    /// The Hub's labels, each under [`LABEL_PREFIX`]; [`HUB_LABEL`] among
    /// them. [`ROLE_LABEL`] is set from `role`.
    pub labels: BTreeMap<String, String>,
    /// The shim's arguments, its mode first.
    pub shim_args: Vec<String>,
    /// How long the runtime waits after signal 15 before killing.
    pub stop_timeout: Duration,
    /// Capabilities given back: exactly [`MAINT_CAPABILITIES`] for
    /// maintenance, none otherwise.
    pub capabilities: Vec<&'static str>,
}

/// Why a plan cannot be made into a body. Names the field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanError {
    pub field: &'static str,
    pub reason: String,
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the container's `{}` is refused: {}",
            self.field, self.reason
        )
    }
}

impl std::error::Error for PlanError {}

fn refuse(field: &'static str, reason: impl Into<String>) -> PlanError {
    PlanError {
        field,
        reason: reason.into(),
    }
}

/// The longest path accepted (`PATH_MAX` less its NUL).
const MAX_PATH: usize = 4095;
/// The longest label value and image variable accepted.
const MAX_VALUE: usize = 4096;
const MAX_LABEL_KEY: usize = 128;
const MAX_LABELS: usize = 64;
const MAX_MOUNTS: usize = 64;
/// The longest container name the runtime accepts.
const MAX_NAME: usize = 253;
/// The longest stop timeout.
pub const MAX_STOP_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

/// Paths no plan may mount on, over, or under: the shim and `/tmp` are
/// the body's own, the others are the runtime's.
const RESERVED_TARGETS: [&str; 5] = [SHIM_PATH, "/tmp", "/proc", "/sys", "/dev"];

/// Shows a value in a message: escaped, and cut at 80 characters.
fn shown(value: &str) -> String {
    let cut: String = value.chars().take(80).collect();
    let more = if cut.len() < value.len() { "..." } else { "" };
    format!("`{}{more}`", cut.escape_debug())
}

fn has_control(value: &str) -> bool {
    value.chars().any(|c| c.is_control())
}

/// The length of `value` as a JSON string written by Go's `encoding/json`,
/// quotes included: `"` and `\` take 2 bytes, `\n`, `\r` and `\t` 2,
/// every other control character, `<`, `>`, `&`, U+2028 and U+2029 6.
/// Never less than what any JSON writer makes of it.
pub fn go_json_len(value: &str) -> usize {
    2 + value
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' => 2,
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => 6,
            c if (c as u32) < 0x20 || c == '\u{7f}' => 6,
            c => c.len_utf8(),
        })
        .sum::<usize>()
}

/// The length of `labels` as a JSON object written by Go: braces, and for
/// each label its key and value ([`go_json_len`]), a `:` and a `,`. Never
/// less than what Podman writes.
pub fn labels_len<'a>(labels: impl IntoIterator<Item = (&'a String, &'a String)>) -> usize {
    labels.into_iter().fold(2usize, |total, (key, value)| {
        total
            .saturating_add(go_json_len(key))
            .saturating_add(go_json_len(value))
            .saturating_add(2)
    })
}

/// A path that is absolute, UTF-8, without control characters, without
/// an empty, `.` or `..` component and without a trailing `/` (but `/`).
fn clean_path(path: &Path, field: &'static str) -> Result<String, PlanError> {
    let Some(text) = path.to_str() else {
        return Err(refuse(field, "the path is not UTF-8"));
    };
    if text.len() > MAX_PATH {
        return Err(refuse(
            field,
            format!("the path is longer than {MAX_PATH} bytes"),
        ));
    }
    if has_control(text) {
        return Err(refuse(
            field,
            format!("{} holds a control character", shown(text)),
        ));
    }
    if !text.starts_with('/') {
        return Err(refuse(field, format!("{} is not absolute", shown(text))));
    }
    if text != "/" {
        for part in text[1..].split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return Err(refuse(
                    field,
                    format!(
                        "{} has an empty, `.` or `..` component; write it plainly",
                        shown(text)
                    ),
                ));
            }
        }
    }
    Ok(text.to_owned())
}

/// Whether `inner` is `outer` or under it, both clean.
fn within(inner: &str, outer: &str) -> bool {
    inner == outer
        || outer == "/"
        || (inner.starts_with(outer) && inner.as_bytes().get(outer.len()) == Some(&b'/'))
}

/// Where in the kind's trees a mount's source is, by §3's mount table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// `data/bundles/<space>/<bundle>`: read-only.
    Bundle,
    /// `data/envs/<key>`: read-only; read-write for its own build.
    Env,
    /// `data/spaces/<space>`: the space's data.
    SpaceData,
    /// `data/runs/<run>/work` and `data/runs/<run>/output`.
    RunTree,
    /// `logs/<name>.log`: one file.
    Log,
    /// `transfer/<op>`: maintenance only, at most one (C90).
    Transfer,
    /// `RUN_ROOT/i/<id>`: an instance's or run's runtime directory.
    RunDir,
    /// `RUN_ROOT/h/<id>`: the Hub socket's directory.
    HubSocketDir,
    /// `RUN_ROOT/b/<build>`: a build's proxy socket's directory.
    ProxySocketDir,
    /// `data/bundles/<space>` (every bundle of a space) and `data/runs/<run>`
    /// (a run's two trees): maintenance only. Nothing deeper, and nothing
    /// under a place: below it the entries are content's, which may be
    /// links, and this check reads paths as text.
    DataTree,
}

impl Place {
    fn as_str(self) -> &'static str {
        match self {
            Place::Bundle => "a bundle",
            Place::Env => "an environment",
            Place::SpaceData => "a space's data",
            Place::RunTree => "a run's working copy or output",
            Place::Log => "a log file",
            Place::Transfer => "an operation's transfer directory",
            Place::RunDir => "a runtime directory",
            Place::HubSocketDir => "a Hub socket's directory",
            Place::ProxySocketDir => "a build proxy's directory",
            Place::DataTree => "a space's bundles or a run's directory",
        }
    }
}

/// The place of a clean, absolute path in the kind's trees, or `None`
/// when it lies at no place §3's mount table names: anywhere outside
/// [`DATA_ROOT`] and [`RUN_ROOT`], the roots themselves, `data`,
/// `transfer`, `logs`, `i`, `h`, `b`, the category directories under
/// `data`, and anything below a place.
///
/// The path is read as text, nothing is opened (see the module's "The
/// mount check is lexical"). Every component of a path this admits is a
/// directory of the kind's trees that only the runtime user and root can
/// change; a link in it would be theirs.
pub fn place_of(path: &str) -> Option<Place> {
    let under = |root: &str| {
        path.strip_prefix(root)
            .and_then(|rest| rest.strip_prefix('/'))
            .map(|rest| rest.split('/').collect::<Vec<_>>())
    };
    if let Some(parts) = under(DATA_ROOT) {
        return match parts.as_slice() {
            ["data", "bundles", _, _] => Some(Place::Bundle),
            ["data", "envs", _] => Some(Place::Env),
            ["data", "spaces", _] => Some(Place::SpaceData),
            ["data", "runs", _, "work" | "output"] => Some(Place::RunTree),
            ["data", "bundles" | "runs", _] => Some(Place::DataTree),
            ["logs", name] if name.len() > 4 && name.ends_with(".log") => Some(Place::Log),
            ["transfer", _] => Some(Place::Transfer),
            _ => None,
        };
    }
    if let Some(parts) = under(RUN_ROOT) {
        return match parts.as_slice() {
            ["i", _] => Some(Place::RunDir),
            ["h", _] => Some(Place::HubSocketDir),
            ["b", _] => Some(Place::ProxySocketDir),
            _ => None,
        };
    }
    None
}

/// Whether `role` may mount `place`, and whether writable.
fn mount_allowed(role: Role, place: Place, writable: bool) -> Result<(), String> {
    let refused = |why: &str| Err(format!("{} {why}", place.as_str()));
    match (role, place) {
        // Maintenance: one tree under `data` or one runtime directory, at
        // most one transfer directory, and its log (counted in `check`).
        (Role::Maint, Place::HubSocketDir | Place::ProxySocketDir) => {
            refused("is not mounted in a maintenance container")
        }
        (Role::Maint, _) => Ok(()),
        (_, Place::Transfer) => refused("is mounted in maintenance containers only"),
        (_, Place::DataTree) => refused("is mounted in maintenance containers only"),
        (_, Place::Bundle) if writable => refused("is read-only"),
        (Role::Build, Place::Env) => Ok(()),
        (_, Place::Env) if writable => refused("is read-only but for its own build"),
        _ => Ok(()),
    }
}

fn check_mounts(plan: &ContainerPlan) -> Result<(), PlanError> {
    let role = plan.role;
    if plan.mounts.len() > MAX_MOUNTS {
        return Err(refuse("mounts", format!("more than {MAX_MOUNTS} mounts")));
    }
    let mut targets: Vec<String> = Vec::new();
    let (mut trees, mut transfers, mut logs) = (0, 0, 0);
    let (mut bytes, mut target_bytes) = (0usize, 0usize);
    let volumes = VolumeRules::of(plan)?;
    for mount in &plan.mounts {
        let source = clean_path(&mount.source, "mounts")?;
        let target = clean_path(&mount.target, "mounts")?;
        bytes += go_json_len(&source) + go_json_len(&target);
        target_bytes += go_json_len(&target);
        let of_volumes = volumes.check(role, &source, &target, mount.writable)?;
        if !of_volumes && source != target {
            return Err(refuse(
                "mounts",
                format!(
                    "{} is mounted at {}; a mount is at the same path inside as outside",
                    shown(&source),
                    shown(&target)
                ),
            ));
        }
        for reserved in RESERVED_TARGETS {
            if within(&target, reserved) || within(reserved, &target) {
                return Err(refuse(
                    "mounts",
                    format!("{} would cover or lie inside `{reserved}`", shown(&target)),
                ));
            }
        }
        // The directory of the volumes, or one volume in it: maintenance's
        // one tree, as a category is. A volume's own mount counts for none.
        if of_volumes {
            trees += 1;
            apart(&target, &targets)?;
            targets.push(target);
            continue;
        }
        // A category directory: maintenance only (C116(2), piece 4.3-M).
        if place_of(&source).is_none() && category_of(&source).is_some() {
            if role != Role::Maint {
                return Err(refuse(
                    "mounts",
                    format!(
                        "{}: a category directory is mounted in maintenance containers only",
                        shown(&source)
                    ),
                ));
            }
            trees += 1;
            apart(&target, &targets)?;
            targets.push(target);
            continue;
        }
        let Some(place) = place_of(&source) else {
            return Err(refuse(
                "mounts",
                format!(
                    "{} is not a place of the kind's trees that a container mounts (§3); \
                     sources lie under `{DATA_ROOT}/data`, `{DATA_ROOT}/transfer`, \
                     `{DATA_ROOT}/logs` and `{RUN_ROOT}`",
                    shown(&source)
                ),
            ));
        };
        mount_allowed(role, place, mount.writable).map_err(|why| {
            refuse(
                "mounts",
                format!(
                    "{}: {why} for a {} container",
                    shown(&source),
                    role.as_str()
                ),
            )
        })?;
        match place {
            Place::Transfer => transfers += 1,
            Place::Log => logs += 1,
            _ => trees += 1,
        }
        apart(&target, &targets)?;
        targets.push(target);
    }
    if role == Role::Maint && (trees > 1 || transfers > 1 || logs > 1) {
        return Err(refuse(
            "mounts",
            "maintenance mounts one tree under `data` or one runtime directory, at most one \
             transfer directory and at most one log",
        ));
    }
    if bytes > MAX_MOUNT_BYTES {
        return Err(refuse(
            "mounts",
            format!("the paths take more than {MAX_MOUNT_BYTES} bytes"),
        ));
    }
    if target_bytes > MAX_TARGET_BYTES {
        return Err(refuse(
            "mounts",
            format!("the paths in the container take more than {MAX_TARGET_BYTES} bytes"),
        ));
    }
    volumes.all_mounted(&targets)
}

/// Refuses a target that is, holds or lies in one of `targets`.
fn apart(target: &str, targets: &[String]) -> Result<(), PlanError> {
    match targets
        .iter()
        .find(|other| within(target, other) || within(other, target))
    {
        None => Ok(()),
        Some(other) => Err(refuse(
            "mounts",
            format!(
                "{} and {} are one inside the other (or the same); no mount lies inside another",
                shown(target),
                shown(other)
            ),
        )),
    }
}

/// The rules of the mounts of volumes (GX-27), made from the plan's
/// volumes once these are checked themselves.
struct VolumeRules<'a> {
    volumes: &'a Volumes,
    /// The directory of the volumes, clean; `None` for a plan without one.
    root: Option<String>,
}

impl<'a> VolumeRules<'a> {
    fn of(plan: &'a ContainerPlan) -> Result<VolumeRules<'a>, PlanError> {
        let volumes = &plan.volumes;
        if volumes.root.as_os_str().is_empty() && volumes.volumes.is_empty() {
            return Ok(VolumeRules {
                volumes,
                root: None,
            });
        }
        let role = plan.role;
        match role {
            Role::Instance | Role::Run => {}
            // It sees the directory at a place of its own, and has no group
            // of a volume's.
            Role::Maint if volumes.volumes.is_empty() => {}
            _ => {
                return Err(refuse(
                    "volumes",
                    format!("a {} container has no volumes", role.as_str()),
                ));
            }
        }
        let root = clean_path(&volumes.root, "volumes")?;
        if [DATA_ROOT, RUN_ROOT]
            .iter()
            .any(|kind| within(&root, kind) || within(kind, &root))
        {
            return Err(refuse(
                "volumes",
                format!(
                    "the directory of the volumes, {}, and the kind's trees are one inside the \
                     other",
                    shown(&root)
                ),
            ));
        }
        let mounts: Vec<VolumeMount> = volumes
            .volumes
            .iter()
            .map(|v| VolumeMount {
                volume_id: v.id,
                target: v.target.clone(),
                read_only: v.read_only,
            })
            .collect();
        openseat_types::spec::check_volume_mounts(&mounts)
            .map_err(|why| refuse("volumes", why.to_string()))?;
        for volume in &volumes.volumes {
            if volume.group == 0 || volume.group == plan.user.1 {
                return Err(refuse(
                    "volumes",
                    format!(
                        "the group {} of {} is no volume's: it is the runtime user's or the \
                         container's own",
                        volume.group, volume.id
                    ),
                ));
            }
        }
        Ok(VolumeRules {
            volumes,
            root: Some(root),
        })
    }

    /// Whether the mount is one of volumes and is right: `false` for one
    /// that the other rules are for.
    fn check(
        &self,
        role: Role,
        source: &str,
        target: &str,
        writable: bool,
    ) -> Result<bool, PlanError> {
        let refused = |why: String| Err(refuse("mounts", why));
        if within(target, VOLUMES_DIR) {
            let Some(root) = self.root.as_ref().filter(|_| role == Role::Maint) else {
                return refused(format!(
                    "{}: the directory of the volumes is mounted in maintenance containers only",
                    shown(target)
                ));
            };
            let right = match target.strip_prefix(VOLUMES_DIR) {
                Some("") => source == root.as_str(),
                Some(rest) => rest[1..].parse::<VolumeId>().is_ok_and(|id| {
                    rest[1..] == id.to_string() && source == format!("{root}{rest}")
                }),
                None => false,
            };
            if !right {
                return refused(format!(
                    "{} at {} is not the directory of the volumes, {}, nor one volume in it",
                    shown(source),
                    shown(target),
                    shown(root)
                ));
            }
            return Ok(true);
        }
        if !(within(target, VOLUMES_MOUNT) || within(VOLUMES_MOUNT, target)) {
            return Ok(false);
        }
        let Some(volume) = self
            .volumes
            .volumes
            .iter()
            .find(|v| v.target == Path::new(target))
        else {
            return refused(format!(
                "no volume of this plan is at {}, and nothing else is mounted at or under \
                 `{VOLUMES_MOUNT}`",
                shown(target)
            ));
        };
        // Whole: any other path, however close, is another directory.
        let right = self.volumes.source(volume.id);
        if source != right.to_string_lossy() {
            return refused(format!(
                "{} is not the directory of the volume {} ({}), which is to be at {}",
                shown(source),
                volume.id,
                shown(&right.to_string_lossy()),
                shown(target)
            ));
        }
        if writable == volume.read_only {
            return refused(format!(
                "the volume {} is {} in this plan, and its mount is not",
                volume.id,
                if volume.read_only {
                    "read-only"
                } else {
                    "read-write"
                }
            ));
        }
        Ok(true)
    }

    /// Every volume of the plan has its mount: without it, the program
    /// would write into the container's own file system.
    fn all_mounted(&self, targets: &[String]) -> Result<(), PlanError> {
        match self
            .volumes
            .volumes
            .iter()
            .find(|v| !targets.iter().any(|t| v.target == Path::new(t)))
        {
            None => Ok(()),
            Some(volume) => Err(refuse(
                "volumes",
                format!("the volume {} has no mount", volume.id),
            )),
        }
    }
}

// ---- Maintenance: category directories and the roots' masks (4.3-M) ----

/// A category directory under `data` (C116(2)): the parent of the
/// per-space, per-key or per-run directories, and `data` itself, the
/// parent of the four. Only a maintenance container mounts one, to make
/// or remove an entry of it; it runs the shim's own operations and no
/// content. [`place_of`] gives `None` for each: no other role may mount
/// one, and nothing below a category but its entries' own places.
///
/// Every component of a category's path is a directory of the kind's
/// trees: `data` is made by the set-up and the four by maintenance
/// (`podman::trees::prepare_categories`), each the runtime user's, mode
/// 0700. Content cannot change any of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    /// `data`: maintenance mounts it only to make the four below.
    Data,
    /// `data/spaces`: the spaces' data directories.
    Spaces,
    /// `data/bundles`: the spaces' bundles, one directory per space.
    Bundles,
    /// `data/envs`: the environments, one directory per key.
    Envs,
    /// `data/runs`: the runs' directories, one per run.
    Runs,
}

impl Category {
    /// The four categories under `data`.
    pub const UNDER_DATA: [Category; 4] = [
        Category::Spaces,
        Category::Bundles,
        Category::Envs,
        Category::Runs,
    ];

    /// The name of the directory under `data`; `None` for `data` itself.
    pub fn name(self) -> Option<&'static str> {
        match self {
            Category::Data => None,
            Category::Spaces => Some("spaces"),
            Category::Bundles => Some("bundles"),
            Category::Envs => Some("envs"),
            Category::Runs => Some("runs"),
        }
    }

    /// Its absolute path, the same inside a container as outside.
    pub fn path(self) -> String {
        match self.name() {
            None => format!("{DATA_ROOT}/data"),
            Some(name) => format!("{DATA_ROOT}/data/{name}"),
        }
    }
}

/// The category directory a clean, absolute path is, if it is one.
pub fn category_of(path: &str) -> Option<Category> {
    [Category::Data]
        .into_iter()
        .chain(Category::UNDER_DATA)
        .find(|category| category.path() == path)
}

/// The two roots of the kind's trees, each masked in a container by a
/// fresh, empty, read-only memory file system before any bind beneath it
/// (C116(1)).
pub const ROOTS: [&str; 2] = [DATA_ROOT, RUN_ROOT];

/// The size of a root's mask, in bytes: it holds nothing, but the mount
/// points of the binds beneath it.
pub const ROOT_MASK_BYTES: u64 = 65_536;

/// Whether a container of `role` has the roots masked (C116(1)): every
/// role since piece 4.3-F (piece 4.3-M masked maintenance alone). The
/// role is kept as an argument so that the rule stays one place.
pub fn masks_roots(role: Role) -> bool {
    let _ = role;
    true
}

/// The places a container of the plan has masked: the roots, and where its
/// volumes are, if it has any.
pub fn masks_of(plan: &ContainerPlan) -> Vec<&'static str> {
    let mut masks = Vec::new();
    if masks_roots(plan.role) {
        masks.extend(ROOTS);
    }
    if !plan.volumes.volumes.is_empty() {
        masks.push(VOLUMES_MOUNT);
    }
    masks
}

/// The mask of one root: a memory file system mounted read-only, with
/// nothing of the image copied into it (`notmpcopyup`: Podman copies what
/// the image holds at a memory file system's place unless told not to,
/// and that could be a link), so that a link the image holds at or below
/// the root's place is hidden before a bind is made beneath it. A link
/// the image holds at a parent of the root (`/var`, `/var/lib`, `/run`)
/// is not hidden by it: see "The mount check is lexical" above.
pub fn root_mask(root: &str) -> Value {
    json!({
        "destination": root,
        "type": "tmpfs",
        "source": "tmpfs",
        "options": [
            "ro",
            "nosuid",
            "nodev",
            "noexec",
            "notmpcopyup",
            "mode=0755",
            format!("size={ROOT_MASK_BYTES}"),
        ],
    })
}

fn check_value(value: &str, field: &'static str, max: usize) -> Result<(), PlanError> {
    if value.len() > max {
        return Err(refuse(field, format!("longer than {max} bytes")));
    }
    if has_control(value) {
        return Err(refuse(
            field,
            format!("{} holds a control character", shown(value)),
        ));
    }
    Ok(())
}

fn check_name(name: &str) -> Result<(), PlanError> {
    let rest = name.strip_prefix("openseat-").unwrap_or("");
    let good = !rest.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-');
    if good {
        Ok(())
    } else {
        Err(refuse(
            "name",
            format!(
                "{} is not `openseat-` followed by letters, digits, `_`, `.` and `-`",
                shown(name)
            ),
        ))
    }
}

/// Whether `id` is an image id as the runtime gives it: 64 lowercase
/// hexadecimal digits.
pub fn is_image_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `key` is a label key of the Hub's: `openseat.` followed by
/// parts of lowercase letters, digits, `_` and `-`, each starting with a
/// letter or a digit, joined by `.`; at most 128 bytes. No such key holds
/// `=`, a space or a pattern character.
pub fn is_label_key(key: &str) -> bool {
    let rest = key.strip_prefix(LABEL_PREFIX).unwrap_or("");
    !rest.is_empty()
        && key.len() <= MAX_LABEL_KEY
        && rest.split('.').all(|part| {
            part.bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        })
}

fn check_label_key(key: &str) -> Result<(), PlanError> {
    if is_label_key(key) {
        Ok(())
    } else {
        Err(refuse(
            "labels",
            format!(
                "the key {} is not `{LABEL_PREFIX}` followed by parts of lowercase letters, \
                 digits, `_` and `-`, each starting with a letter or digit, joined by `.`",
                shown(key)
            ),
        ))
    }
}

/// Checks everything the plan holds that the body is made from.
pub fn check(plan: &ContainerPlan) -> Result<(), PlanError> {
    let role = plan.role;
    check_name(&plan.name)?;
    if !is_image_id(&plan.image_id) {
        return Err(refuse(
            "image",
            format!(
                "{} is not an image id (64 lowercase hexadecimal digits); a container is made \
                 from an id, never a name",
                shown(&plan.image_id)
            ),
        ));
    }
    match (role, plan.user) {
        (Role::Maint, (0, 0)) => {}
        (Role::Maint, _) => {
            return Err(refuse("user", "maintenance runs as 0:0 of the mapping"));
        }
        (_, (0, _) | (_, 0)) => {
            return Err(refuse(
                "user",
                format!("a {} container never runs as id 0", role.as_str()),
            ));
        }
        _ => {}
    }
    let work_dir = clean_path(&plan.work_dir, "work_dir")?;
    if matches!(role, Role::Maint | Role::Probe) && work_dir != "/" {
        return Err(refuse(
            "work_dir",
            format!("a {} container works in `/`", role.as_str()),
        ));
    }
    if plan.image_env.path.is_empty() {
        return Err(refuse("env", "the image's `PATH` is empty"));
    }
    check_value(&plan.image_env.path, "env", MAX_VALUE)?;
    let mut env_bytes = go_json_len("PATH") + go_json_len(&plan.image_env.path);
    if let Some(lang) = &plan.image_env.lang {
        check_value(lang, "env", MAX_VALUE)?;
        env_bytes += go_json_len("LANG") + go_json_len(lang);
    }
    if env_bytes > MAX_ENV_BYTES {
        return Err(refuse(
            "env",
            format!("`PATH` and `LANG` take more than {MAX_ENV_BYTES} bytes"),
        ));
    }
    check_mounts(plan)?;
    if plan.tmp_bytes == 0 {
        return Err(refuse("mounts", "`/tmp` has no size"));
    }
    if plan.limits.memory_bytes == 0 {
        return Err(refuse("resource_limits", "no memory"));
    }
    if plan.limits.cpu_quota < 1000 {
        return Err(refuse(
            "resource_limits",
            "a CPU quota under 1,000 microseconds per period",
        ));
    }
    if plan.limits.pids == 0 {
        return Err(refuse("resource_limits", "no process"));
    }
    if plan.network == Net::Pasta && !role.may_have_network() {
        return Err(refuse(
            "netns",
            format!("a {} container has no network", role.as_str()),
        ));
    }
    if plan.labels.len() > MAX_LABELS {
        return Err(refuse("labels", format!("more than {MAX_LABELS} labels")));
    }
    let mut label_bytes = go_json_len(ROLE_LABEL) + go_json_len(role.as_str());
    for (key, value) in &plan.labels {
        check_label_key(key)?;
        if key == ROLE_LABEL {
            return Err(refuse(
                "labels",
                format!("`{ROLE_LABEL}` is set from the role"),
            ));
        }
        check_value(value, "labels", MAX_VALUE)?;
        label_bytes += go_json_len(key) + go_json_len(value);
    }
    if label_bytes > MAX_LABEL_BYTES {
        return Err(refuse(
            "labels",
            format!("the labels take more than {MAX_LABEL_BYTES} bytes"),
        ));
    }
    if plan.labels.get(HUB_LABEL).is_none_or(|v| v.is_empty()) {
        return Err(refuse(
            "labels",
            format!("`{HUB_LABEL}` is missing: the Hub finds its containers by it"),
        ));
    }
    match plan.shim_args.first() {
        Some(mode) if mode == role.shim_mode() => {}
        _ => {
            return Err(refuse(
                "command",
                format!(
                    "the shim's first argument must be `{}` for a {} container",
                    role.shim_mode(),
                    role.as_str()
                ),
            ));
        }
    }
    let mut command_bytes = 2usize;
    for arg in &plan.shim_args {
        if arg.contains('\0') {
            return Err(refuse("command", "an argument holds a NUL byte"));
        }
        command_bytes = command_bytes.saturating_add(go_json_len(arg) + 1);
        if command_bytes > MAX_COMMAND_BYTES {
            return Err(refuse(
                "command",
                format!("the command takes more than {MAX_COMMAND_BYTES} bytes"),
            ));
        }
    }
    // The shim's own look at who it is: with volumes, and only then.
    let own = plan
        .shim_args
        .iter()
        .position(|a| a == "--")
        .unwrap_or(plan.shim_args.len());
    let given = |option: &str| -> Vec<&str> {
        plan.shim_args[..own]
            .windows(2)
            .filter(|pair| pair[0] == option)
            .map(|pair| pair[1].as_str())
            .collect()
    };
    let (groups, ids) = (plan.volumes.groups_arg(), user_arg(plan.user));
    for (option, wanted) in [("--groups", groups.as_str()), ("--as", ids.as_str())] {
        let right = match plan.volumes.volumes.is_empty() {
            true => given(option).is_empty(),
            false => given(option) == [wanted],
        };
        if !right {
            return Err(refuse(
                "command",
                format!("the shim's `{option}` is not what the plan has for its volumes"),
            ));
        }
    }
    let mut caps: Vec<&str> = plan.capabilities.clone();
    caps.sort_unstable();
    let mut wanted: Vec<&str> = if role == Role::Maint {
        MAINT_CAPABILITIES.to_vec()
    } else {
        Vec::new()
    };
    wanted.sort_unstable();
    if caps != wanted {
        return Err(refuse(
            "cap_add",
            if role == Role::Maint {
                format!(
                    "maintenance is given exactly {}",
                    MAINT_CAPABILITIES.join(", ")
                )
            } else {
                format!("a {} container is given no capability", role.as_str())
            },
        ));
    }
    if plan.stop_timeout > MAX_STOP_TIMEOUT {
        return Err(refuse("stop_timeout", "longer than a day"));
    }
    Ok(())
}

fn bind(source: &str, target: &str, writable: bool) -> Value {
    json!({
        "destination": target,
        "type": "bind",
        "source": source,
        "options": [if writable { "rw" } else { "ro" }, "nosuid", "nodev"],
    })
}

/// The body of `POST /containers/create` for the plan: every field of
/// [`FIELDS`], each with the value §3's table gives (C93), and no larger
/// than [`MAX_BODY_BYTES`].
/// The `HOME` every create body names (C127(6)), so that it never comes
/// from the image's user database: `/root` for maintenance, which runs as
/// the id 0, and the working directory for every other role.
pub fn home_of(plan: &ContainerPlan) -> String {
    if plan.role == Role::Maint {
        "/root".to_owned()
    } else {
        plan.work_dir.to_string_lossy().into_owned()
    }
}

/// The body's `stop_timeout`: the plan's, in whole seconds, rounded up.
pub fn stop_timeout_secs(plan: &ContainerPlan) -> u64 {
    plan.stop_timeout.as_secs() + u64::from(plan.stop_timeout.subsec_nanos() > 0)
}

pub fn create_body(plan: &ContainerPlan) -> Result<Value, PlanError> {
    check(plan)?;

    let mut env = Map::new();
    env.insert("PATH".into(), Value::String(plan.image_env.path.clone()));
    if let Some(lang) = &plan.image_env.lang {
        env.insert("LANG".into(), Value::String(lang.clone()));
    }
    env.insert("HOME".into(), Value::String(home_of(plan)));

    let mut labels = Map::new();
    for (key, value) in &plan.labels {
        labels.insert(key.clone(), Value::String(value.clone()));
    }
    labels.insert(ROLE_LABEL.into(), Value::String(plan.role.as_str().into()));

    let mut mounts = vec![bind(SHIM_PATH, SHIM_PATH, false)];
    mounts.extend(masks_of(plan).into_iter().map(root_mask));
    for mount in &plan.mounts {
        // Checked as clean UTF-8 above.
        let source = mount.source.to_str().unwrap_or_default();
        let target = mount.target.to_str().unwrap_or_default();
        mounts.push(bind(source, target, mount.writable));
    }
    mounts.push(json!({
        "destination": "/tmp",
        "type": "tmpfs",
        "source": "tmpfs",
        "options": ["rw", "nosuid", "nodev", format!("size={}", plan.tmp_bytes)],
    }));

    let (netns, network_options, dns_server) = match plan.network {
        Net::None => (json!({"nsmode": "none"}), json!({}), json!([])),
        Net::Pasta => (
            json!({"nsmode": "pasta"}),
            json!({"pasta": PASTA_OPTIONS}),
            json!([DNS_ADDRESS]),
        ),
    };

    let cap_add: Vec<&str> = if plan.role == Role::Maint {
        MAINT_CAPABILITIES.to_vec()
    } else {
        Vec::new()
    };

    let limits = &plan.limits;
    let stop_timeout = stop_timeout_secs(plan);

    let mut body = json!({
        "name": plan.name,
        "image": plan.image_id,
        "entrypoint": [SHIM_PATH],
        "command": plan.shim_args,
        "unsetenvall": true,
        "env": env,
        "env_host": false,
        "httpproxy": false,
        "user": user_arg(plan.user),
        "work_dir": plan.work_dir.to_str().unwrap_or_default(),
        "cap_drop": ["ALL"],
        "cap_add": cap_add,
        "privileged": false,
        "no_new_privileges": true,
        "seccomp_policy": "default",
        "seccomp_profile_path": SECCOMP_PATH,
        "oci_runtime": OCI_RUNTIME,
        "read_only_filesystem": true,
        "read_only_tmpfs": false,
        "umask": umask_of(plan),
        "userns": {"nsmode": "host"},
        "pidns": {"nsmode": "private"},
        "ipcns": {"nsmode": "shareable"},
        "utsns": {"nsmode": "private"},
        "cgroupns": {"nsmode": "private"},
        "cgroups_mode": "enabled",
        "devices": [],
        "shm_size": SHM_BYTES,
        "oom_score_adj": OOM_SCORE_ADJ,
        "r_limits": RLIMITS
            .iter()
            .map(|name| json!({
                "type": name,
                "soft": RLIMIT_SERVICE_MAX,
                "hard": RLIMIT_SERVICE_MAX,
            }))
            .collect::<Vec<_>>(),
    });
    // In two parts: one `json!` of every field passes the macro's
    // recursion limit.
    let rest = json!({
        "netns": netns,
        "network_options": network_options,
        "dns_server": dns_server,
        "dns_search": ["."],
        "hostadd": [],
        "use_image_hosts": false,
        "use_image_resolve_conf": false,
        "publish_image_ports": false,
        "portmappings": [],
        "expose": {},
        "image_volume_mode": "ignore",
        "healthconfig": {"Test": ["NONE"]},
        "systemd": "false",
        "init": false,
        "terminal": false,
        "stdin": false,
        "resource_limits": {
            "memory": {"limit": limits.memory_bytes, "swap": limits.memory_bytes},
            "cpu": {"quota": limits.cpu_quota, "period": CPU_PERIOD},
            "pids": {"limit": limits.pids},
        },
        "log_configuration": {"driver": "none"},
        "labels": labels,
        "mounts": mounts,
        "stop_signal": 15,
        "stop_timeout": stop_timeout,
        "restart_policy": "no",
        "remove": false,
    });
    if let (Some(fields), Value::Object(rest)) = (body.as_object_mut(), rest) {
        fields.extend(rest);
        // Only with volumes: a container without one keeps the body it had,
        // so that no upgrade replaces it.
        let groups = plan.volumes.groups();
        if !groups.is_empty() {
            let groups: Vec<String> = groups.iter().map(u32::to_string).collect();
            fields.insert("groups".into(), json!(groups));
        }
    }
    let size = serde_json::to_vec(&body)
        .map(|b| b.len())
        .unwrap_or(usize::MAX);
    if size > MAX_BODY_BYTES {
        return Err(refuse(
            "body",
            format!("the body would take {size} bytes, more than {MAX_BODY_BYTES}"),
        ));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn within_compares_components() {
        assert!(within("/tmp", "/tmp"));
        assert!(within("/tmp/x", "/tmp"));
        assert!(!within("/tmpx", "/tmp"));
        assert!(within("/usr/lib/openseat/shim", "/usr"));
        assert!(within("/a", "/"));
    }

    #[test]
    fn limits_from_a_spec() {
        let spec = openseat_types::spec::Limits {
            cpu: 1.5,
            memory: openseat_types::units::ByteSize::from_bytes(512 << 20),
            pids: 256,
        };
        let limits = Limits::from_spec(&spec);
        assert_eq!(limits.cpu_quota, 150_000);
        assert_eq!(limits.memory_bytes, 512 << 20);
        assert_eq!(limits.pids, 256);
    }

    #[test]
    fn go_json_len_is_never_less_than_serdes() {
        for s in [
            "",
            "a",
            "\"\\",
            "<&>",
            "\n\t\u{1}\u{7f}",
            "é\u{2028}",
            "plain path/x",
        ] {
            let serde = serde_json::to_string(s).unwrap().len();
            assert!(go_json_len(s) >= serde, "{s:?}");
        }
        assert_eq!(go_json_len("<"), 8);
        assert_eq!(go_json_len("ab"), 4);
    }

    #[test]
    fn labels_len_is_never_less_than_serdes() {
        let mut labels = BTreeMap::new();
        assert_eq!(labels_len(&labels), 2);
        labels.insert("a".to_owned(), "<b>".to_owned());
        labels.insert("c\"".to_owned(), String::new());
        let serde = serde_json::to_string(&labels).unwrap().len();
        assert!(labels_len(&labels) >= serde);
        // {"a":"<b>","c\"":""} as Go writes it is 30 bytes; one
        // more is counted for a `,` after the last label.
        assert_eq!(labels_len(&labels), 2 + (3 + 15 + 2) + (5 + 2 + 2));
        assert_eq!(labels_len(&labels), 31);
    }
}
