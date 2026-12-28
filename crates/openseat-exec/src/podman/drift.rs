//! What the runtime made, compared with the plan (C113(3)).
//!
//! The create body pins every field an explicit value can pin
//! ([`crate::podman::spec`]). [`differences`] checks, in the container's
//! `inspect` answer, every field of that body Podman reports back, and
//! what no value of the body can pin and `containers.conf` could add: the
//! AppArmor profile, SELinux labelling, annotations, devices and volumes,
//! the time zone. Libpod drops a body field it does not know without an
//! error, so a Podman version that reads a field under another name, or a
//! mistyped field, would otherwise go unseen. [`COMPARED`] and
//! [`NOT_COMPARED`] name, for every field of the body, what compares it or
//! why nothing can; a test walks the body and fails on a field in neither.
//!
//! Piece 4.3-F calls it with the container's `inspect` answer, the
//! runtime's `info` answer, the plan, the runtime service's own limits
//! ([`ServiceLimits`]) and whether the host has the set-up, after the
//! create and the `init` and before the start, and refuses to start a
//! container for which it reports anything (and deletes it). Every
//! maintenance container is compared so too, by
//! [`crate::podman::maint::Maint::run`] (C120(1)); its roots' masks are in
//! `HostConfig.Tmpfs` beside `/tmp` ([`MASK_OPTIONS`]).
//!
//! # Compared once initialised (C123(1))
//!
//! The recording of Podman 4.9.3 (`inspect-created.json`,
//! `inspect-initialized.json`, `inspect.json`, and the same for a
//! maintenance container) shows that a container only created is not yet
//! what will run: `init` adds Podman's two annotations ([`ANNOTATIONS`])
//! and the variables `HOME` and `HOSTNAME` (`HOME` because the recorded
//! body named none; every body of the Hub's names it now, C127(6), and
//! the answer must keep the body's); from `initialized` to running
//! only the state changes. So the kind creates, initialises (`init`),
//! inspects, compares, and only then starts. An answer in another state
//! than [`COMPARED_STATES`] (a container only created) is never taken as
//! compared: [`differences`] reports its state alone.
//!
//! The set-up's `containers.conf` gives every container the annotation
//! [`CONF_CANARY_KEY`] from its create on. The kind is told whether the
//! host has the set-up (`setup`: 4.3-F knows it from the set-up's record,
//! [`openseat_types::podman::SETUP_FILE`], at the kind's start); then the
//! canary is required beside Podman's two, and otherwise it is a
//! difference like any other annotation.
//!
//! A mount that `mounts.conf` or an OCI hook adds is not in any inspect
//! answer, in any state (recorded: `inspect-default-mount-*.json`).
//! [`UNSEEN`] says what covers that.
//!
//! # What an inspect answer cannot show
//!
//! The answer holds what Podman stored from the request, not what the
//! kernel enforces:
//!
//! *   The limits (memory, swap, CPU, processes, the OOM score, open files
//!     and processes) are the values stored. Where the cgroup controllers
//!     are not delegated to the runtime user, or a rootless runtime raises
//!     the OOM score to its own, the answer still matches. The check of
//!     the cgroups mode (`Cgroups` `default`) covers only a container made
//!     with no cgroup at all.
//! *   The seccomp filter's path is not in the answer; only a filter turned
//!     off from Podman's command line shows (`SecurityOpt`).
//! *   pasta's options, and whether `/etc/hosts` and `/etc/resolv.conf`
//!     come from the image, are not in the answer.
//! *   Sysctls: an inspect answer never holds `containers.conf`'s
//!     `default_sysctls`. Podman accepts only sysctls of namespaces
//!     (`net.*`, `fs.mqueue.*`, IPC's `kernel.*`), and every namespace is
//!     the container's own, so a sysctl reaches nothing outside it.
//!     [`differences`] still reports any sysctl an answer holds.
//! *   Where a mount lands: `Mounts` shows each target as the body wrote
//!     it, not as resolved in the image's root (see `spec`, "The mount
//!     check is lexical").
//!
//! So piece 4.3-F, once per runtime and kind (and the research recorder,
//! `tests/research/record-podman-fixtures.sh`, on every recording), reads
//! from inside a started container what was applied: `memory.max`,
//! `memory.swap.max`, `pids.max` and `cpu.max` of its cgroup;
//! `/proc/1/oom_score_adj`; the open-file and process limits in
//! `/proc/1/limits`, against the service's hard limits; `Seccomp: 2` in
//! `/proc/1/status`. That check is not here: it needs a running container.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde_json::{Value, json};

use openseat_types::podman::{CONF_CANARY_KEY, CONF_CANARY_VALUE};

use crate::podman::api::{ContainerInspect, Info};
use crate::podman::spec::{
    self, CPU_PERIOD, ContainerPlan, DNS_ADDRESS, LABEL_PREFIX, MAINT_CAPABILITIES, Net,
    OCI_RUNTIME, OOM_SCORE_ADJ, ROLE_LABEL, ROOT_MASK_BYTES, Role, SHIM_PATH, SHM_BYTES,
};

/// Podman's own annotations of a container of the Hub's once initialised
/// (recorded: `init` adds them; a container only created has none): the
/// stop signal is the body's, 15. With the set-up's `containers.conf`, its
/// canary ([`CONF_CANARY_KEY`]) is there too, from the create on. Any other
/// comes from another `containers.conf` or a later Podman, and is
/// reported. Podman 4.9 never copies an image's annotations.
pub const ANNOTATIONS: [(&str, &str); 2] = [
    ("io.container.manager", "libpod"),
    ("org.opencontainers.image.stopSignal", "15"),
];

/// The states in which an answer is compared: initialised, and the states
/// after a start (recorded: nothing but the state changes from
/// `initialized` on). Any other state, `created` above all, is reported as
/// a difference of its own: what will run is not complete before `init`.
pub const COMPARED_STATES: [&str; 3] = ["initialized", "running", "exited"];

/// What adds to a container without showing in any inspect answer, in any
/// state, with what covers it instead (C123(1)): not fields of the body,
/// so not in [`NOT_COMPARED`].
pub const UNSEEN: &[(&str, &str)] = &[
    (
        "a default mount (`mounts.conf`)",
        "recorded: a mount `mounts.conf` adds works in the container and is in no inspect \
         answer, at `created`, `initialized` or `running` (`inspect-default-mount-*.json`). \
         Covered by the set-up alone, which starts the service with `--default-mounts-file` \
         naming its own empty file (C115(4); the step-0b run shows neither the system's nor \
         the runtime user's `mounts.conf` is then read); a change of that file's content makes \
         the kind probe again (the record's key, C134(5)). The kind reads neither the \
         service's command line nor a container's mount table: a service started otherwise \
         after the set-up is not seen (C134(6))",
    ),
    (
        "a mount an OCI hook adds",
        "a hook runs in the OCI runtime, after Podman wrote what it reports. Covered by the \
         set-up's `containers.conf` alone, which names the hooks directories (none); a change \
         of its content makes the kind probe again (C134(5)). No container's mount table is \
         read (C134(6))",
    ),
];

/// The SELinux type of a container's processes where SELinux is enforced:
/// container-selinux's confined type.
pub const SELINUX_TYPE: &str = "container_t";

/// The limits a container has, exactly: those of `spec::RLIMITS`, as an
/// inspect answer names them.
pub const ULIMITS: [&str; 2] = ["RLIMIT_NOFILE", "RLIMIT_NPROC"];

/// The stop signal of every container of the Hub's (the body's
/// `stop_signal`).
pub const STOP_SIGNAL: u64 = 15;

/// The annotations a runtime derives from the stop signal and the stop
/// timeout at `init` (recorded on Podman 5.7.0 with the systemd cgroup
/// manager; Podman 4.9 adds neither): accepted only when they say what the
/// plan says (C143(2)). `KillSignal` is the signal's number;
/// `TimeoutStopUSec` is `uint64 <microseconds>`, read strictly by
/// [`derived_annotation_right`]. Any other key, and these with any other
/// value, is a difference as before.
pub const DERIVED_ANNOTATIONS: [&str; 2] = [
    "org.systemd.property.KillSignal",
    "org.systemd.property.TimeoutStopUSec",
];

/// Whether the annotation `key` with `value`, one the plan did not name,
/// is one of [`DERIVED_ANNOTATIONS`] saying exactly the plan's stop signal
/// or stop timeout of `stop_timeout_secs` seconds (C143(2)).
/// `TimeoutStopUSec` must be `uint64 ` and a decimal number of
/// microseconds with no sign, no leading zero and no other character.
pub fn derived_annotation_right(key: &str, value: &str, stop_timeout_secs: u64) -> bool {
    match key {
        "org.systemd.property.KillSignal" => value == STOP_SIGNAL.to_string(),
        "org.systemd.property.TimeoutStopUSec" => {
            let Some(number) = value.strip_prefix("uint64 ") else {
                return false;
            };
            let digits = !number.is_empty()
                && number.bytes().all(|b| b.is_ascii_digit())
                && (number == "0" || !number.starts_with('0'));
            digits && number.parse::<u64>().ok() == stop_timeout_secs.checked_mul(1_000_000)
        }
        _ => false,
    }
}

/// The options of a root's mask (C116(1)) as `HostConfig.Tmpfs` is
/// assumed to report them: the body's options in order, but
/// `notmpcopyup`, which Podman reads as "no `tmpcopyup`" and is assumed
/// not to repeat, then `rprivate`; the recorded `/tmp` shows the same
/// order with `tmpcopyup` at the end. **Assumed until a maintenance
/// container's inspect is recorded** (`tests/research/record-podman-fixtures.sh`,
/// `inspect-maint.json`): what is compared is the set below, not the order.
///
/// A mask must have `ro`, `nosuid`, `nodev`, `noexec`, its size
/// ([`ROOT_MASK_BYTES`]) and mode 0755 (as `mode=0755` or `mode=755`), and
/// none of `rw`, `exec`, `suid`, `dev` or `tmpcopyup`.
pub const MASK_OPTIONS: [&str; 4] = ["ro", "nosuid", "nodev", "noexec"];

/// The variable Podman 4.9 adds to the body's `PATH`, `LANG` and `HOME`
/// at `init`: the container's host name, its short id (recorded). `HOME`
/// is the body's own ([`spec::home_of`], C127(6)): Podman adds one only
/// where the body names none, from the image's user database, which the
/// kind never relies on.
pub const ADDED_ENV: [&str; 1] = ["HOSTNAME"];

/// The length of the short id Podman gives a container as its host name.
pub const SHORT_ID: usize = 12;

/// Every field of the create body that [`differences`] compares, as a path
/// of keys in the body (`.` between keys), with what each reports when it
/// differs ([`Difference::what`]). A path covers the object under it, but
/// never an array: an array of objects is walked element by element,
/// each named by its `type` (`mounts[bind]`, `r_limits[nofile]`), and a
/// list of mount options option by option, each named by its word before
/// any `=` (`mounts[tmpfs].options[size]`). So a mount kind, an option or
/// a limit added to the body later needs its own line here (C120(1)).
pub const COMPARED: &[(&str, &[&str])] = &[
    ("name", &["the name"]),
    ("image", &["the image"]),
    ("entrypoint", &["the entrypoint"]),
    ("command", &["the command"]),
    ("unsetenvall", &["the environment"]),
    ("env", &["the environment"]),
    ("env_host", &["the environment"]),
    ("httpproxy", &["the environment"]),
    ("user", &["the user"]),
    ("work_dir", &["the working directory"]),
    ("cap_drop", &["the capabilities"]),
    ("cap_add", &["the capabilities"]),
    ("privileged", &["privilege"]),
    ("no_new_privileges", &["the security options"]),
    ("oci_runtime", &["the OCI runtime"]),
    ("read_only_filesystem", &["the read-only root"]),
    ("umask", &["the umask"]),
    ("groups", &["the groups"]),
    ("userns", &["the user namespace"]),
    ("pidns", &["the process namespace"]),
    ("ipcns", &["the IPC namespace"]),
    ("utsns", &["the host-name namespace"]),
    ("cgroupns", &["the cgroup namespace"]),
    ("cgroups_mode", &["the cgroups mode"]),
    ("devices", &["the devices"]),
    ("shm_size", &["the shared memory size"]),
    ("oom_score_adj", &["the OOM score"]),
    (
        "r_limits[nofile].type",
        &["the limits on open files and processes"],
    ),
    (
        "r_limits[nofile].soft",
        &["the limits on open files and processes"],
    ),
    (
        "r_limits[nofile].hard",
        &["the limits on open files and processes"],
    ),
    (
        "r_limits[nproc].type",
        &["the limits on open files and processes"],
    ),
    (
        "r_limits[nproc].soft",
        &["the limits on open files and processes"],
    ),
    (
        "r_limits[nproc].hard",
        &["the limits on open files and processes"],
    ),
    ("netns", &["the network"]),
    ("dns_server", &["the name servers"]),
    ("dns_search", &["the search domains"]),
    ("hostadd", &["the extra hosts"]),
    ("publish_image_ports", &["the published ports"]),
    ("portmappings", &["the published ports"]),
    ("image_volume_mode", &["the mounts"]),
    ("healthconfig", &["the health check"]),
    ("init", &["the first process"]),
    ("terminal", &["the terminal"]),
    ("stdin", &["standard input"]),
    ("resource_limits.memory.limit", &["the memory limit"]),
    (
        "resource_limits.memory.swap",
        &["the memory and swap limit"],
    ),
    ("resource_limits.cpu.quota", &["the CPU quota"]),
    ("resource_limits.cpu.period", &["the CPU period"]),
    ("resource_limits.pids.limit", &["the process limit"]),
    ("log_configuration", &["the log driver"]),
    ("labels", &["the labels"]),
    // Binds: `Mounts`, each `nosuid`, `nodev`, `rprivate`, as writable as
    // the plan says.
    ("mounts[bind].destination", &["the mounts"]),
    ("mounts[bind].source", &["the mounts"]),
    ("mounts[bind].type", &["the mounts"]),
    ("mounts[bind].options[rw]", &["the mounts"]),
    ("mounts[bind].options[ro]", &["the mounts"]),
    ("mounts[bind].options[nosuid]", &["the mounts"]),
    ("mounts[bind].options[nodev]", &["the mounts"]),
    // Memory file systems: `HostConfig.Tmpfs`, `/tmp` and, for a role whose
    // roots are masked, each root's mask (C116(1), C120(1)).
    ("mounts[tmpfs].destination", &["the memory-backed mounts"]),
    ("mounts[tmpfs].type", &["the memory-backed mounts"]),
    ("mounts[tmpfs].options[rw]", &["the memory-backed mounts"]),
    ("mounts[tmpfs].options[ro]", &["the memory-backed mounts"]),
    (
        "mounts[tmpfs].options[nosuid]",
        &["the memory-backed mounts"],
    ),
    (
        "mounts[tmpfs].options[nodev]",
        &["the memory-backed mounts"],
    ),
    (
        "mounts[tmpfs].options[noexec]",
        &["the memory-backed mounts"],
    ),
    (
        "mounts[tmpfs].options[notmpcopyup]",
        &["the memory-backed mounts"],
    ),
    ("mounts[tmpfs].options[mode]", &["the memory-backed mounts"]),
    ("mounts[tmpfs].options[size]", &["the memory-backed mounts"]),
    ("stop_signal", &["the stop signal"]),
    ("stop_timeout", &["the stop timeout"]),
    ("restart_policy", &["the restart policy"]),
    ("remove", &["removal"]),
];

/// Every field of the create body that an inspect answer of Podman 4.9 does
/// not show, with what stands in for a comparison.
pub const NOT_COMPARED: &[(&str, &str)] = &[
    (
        "seccomp_policy",
        "not in the answer. Stands in: `SecurityOpt` holds no `seccomp=` (a filter turned off \
         from the command line); `Seccomp: 2` in /proc/1/status shows that some filter is in \
         force, not which. The establishment's `seccomp-filter` attempt stands in: \
         `unshare(0)`, which the Hub's filter refuses with `EPERM` (C120(5)). Whether \
         Podman's default filter of 4.9 lets it through, so that the attempt tells the two \
         apart, is to be tried on a real host",
    ),
    (
        "seccomp_profile_path",
        "not in the answer (the path is in the runtime's own config.json only), and Podman's \
         default filter would also give `Seccomp: 2`. The establishment's `seccomp-filter` \
         attempt stands in (`unshare(0)` refused with `EPERM`, C120(5)), with the doubt named \
         for `seccomp_policy`; the profile's content is in the record's key (C134(5))",
    ),
    (
        "read_only_tmpfs",
        "not in the answer. When true, Podman adds memory-backed mounts at /run, /tmp and \
         /var/tmp: the check of the memory-backed mounts (only `/tmp`) stands in",
    ),
    (
        "network_options",
        "pasta's options are not in an answer of Podman 4.9. Stands in: `NetworkMode`. Until \
         4.3-F, nothing more on the operator's host: 4.3-F's establishment will have a probe \
         container with an allowed network try a listener the Hub opens on the host's \
         loopback, through its own loopback and through the gateway's address, and any reach \
         will refuse `allow` (C120(5)). The research recorder keeps pasta's arguments of one \
         recording only; it is not a check at run time",
    ),
    (
        "mounts[tmpfs].source",
        "a memory file system has no source: the word `tmpfs` is only a name, and an inspect \
         answer shows none. Stands in: `HostConfig.Tmpfs` holds the destination, and no other \
         kind of mount is accepted at it",
    ),
    (
        "use_image_hosts",
        "not in the answer. Stands in: the extra hosts (`ExtraHosts`); the recorder reports \
         what /etc/hosts holds, as yes, no and counts",
    ),
    (
        "use_image_resolve_conf",
        "not in the answer. Stands in: the name servers and search domains; the recorder \
         reports what /etc/resolv.conf holds, as yes and no",
    ),
    (
        "expose",
        "an exposed port is not shown, and exposing one opens nothing. Stands in: the \
         published ports (`PortBindings`, `PublishAllPorts`)",
    ),
    (
        "systemd",
        "not in the answer. Systemd mode would add memory-backed mounts (/run, /run/lock, \
         /var/log/journal) and the variable `container`: the memory-backed mounts and the \
         environment stand in",
    ),
];

/// The hard limits of the runtime service's own process (the API service
/// under the runtime user's manager), which a container's open-file and
/// process limits must equal: the body asks for them as -1, and a rootless
/// Podman puts the service's hard limit in its place. Piece 4.3-F reads
/// them from `/proc/<service pid>/limits`, or from what the unit sets.
/// `u64::MAX` is no limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceLimits {
    pub open_files: u64,
    pub processes: u64,
}

/// One way the container differs from the plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    /// What differs, in words: one of [`COMPARED`]'s, or the AppArmor
    /// profile, the process label, the annotations, the time zone, the
    /// sysctls or the container's `HostConfig`.
    pub what: &'static str,
    /// What the plan or the host asks for.
    pub wanted: String,
    /// What the runtime made, escaped and cut; "nothing" when the answer
    /// does not say.
    pub found: String,
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: wanted {}, found {}",
            self.what, self.wanted, self.found
        )
    }
}

/// Shows a value of the answer: escaped, cut at 200 characters.
fn shown(value: impl fmt::Debug) -> String {
    let text = format!("{value:?}");
    let cut: String = text.chars().take(200).collect();
    if cut.len() < text.len() {
        format!("{}...", cut.escape_debug())
    } else {
        cut.escape_debug().to_string()
    }
}

fn found<T: fmt::Debug>(value: &Option<T>) -> String {
    match value {
        Some(value) => shown(value),
        None => "nothing".to_owned(),
    }
}

/// A set of capabilities as the answer gives it: `null` is empty, absent
/// or not a list of names is `None`.
fn caps(value: &Option<Value>) -> Option<BTreeSet<String>> {
    match value.as_ref()? {
        Value::Null => Some(BTreeSet::new()),
        Value::Array(items) => items
            .iter()
            .map(|c| c.as_str().map(str::to_owned))
            .collect(),
        _ => None,
    }
}

/// Every way `container` differs from what `plan` asked for, from what the
/// host enforces as `info` says it, and from the service's limits; empty
/// when nothing does. See [`COMPARED`] for the body's fields, and:
///
/// *   the AppArmor profile: none where AppArmor is not enabled for the
///     runtime (always so for a rootless Podman), a profile other than
///     `unconfined` where it is;
/// *   the process label: none where SELinux is not enabled, of the type
///     [`SELINUX_TYPE`] where it is;
/// *   the state: one of [`COMPARED_STATES`]; in any other, nothing else is
///     compared and the state is the one difference;
/// *   the annotations: exactly [`ANNOTATIONS`], and the set-up's canary
///     ([`CONF_CANARY_KEY`]) when `setup` says the host has the set-up,
///     besides [`DERIVED_ANNOTATIONS`] that say what the plan says;
/// *   the environment: the plan's `PATH`, `LANG` and `HOME`
///     ([`spec::home_of`]) and `HOSTNAME` the short id, and nothing else;
/// *   the time zone: none; no sysctl.
///
/// What the answer or `info` does not say is a difference, never taken
/// for a match. The one exception, on every version (C143(1)): a time
/// zone, sysctl list or `HostConfig.Init` the answer leaves out is read as
/// empty, as the plan asks for none of them (Go's `omitempty`; recorded so
/// on Podman 4.9.3 and 5.7.0). Present with a value, each is a difference.
///
/// The annotations may also hold [`DERIVED_ANNOTATIONS`] when they say the
/// plan's stop signal and stop timeout (C143(2)).
pub fn differences(
    container: &ContainerInspect,
    info: &Info,
    plan: &ContainerPlan,
    service: &ServiceLimits,
    setup: bool,
) -> Vec<Difference> {
    let status = container.state.status.as_deref();
    if !status.is_some_and(|s| COMPARED_STATES.contains(&s)) {
        return vec![Difference {
            what: "the state",
            wanted: "`initialized` (after `init`) or later: a container only created is not \
                     yet what will run, and is never taken as compared"
                .into(),
            found: found(&container.state.status),
        }];
    }
    let mut out = Vec::new();
    let mut differ = |what: &'static str, wanted: String, found: String| {
        out.push(Difference {
            what,
            wanted,
            found,
        })
    };
    let security = &info.host.security;
    let config = &container.config;

    // What `containers.conf` could add (C113(3)).
    let profile = container.apparmor_profile.as_deref();
    match security.apparmor_enabled {
        Some(true) => {
            if profile.is_none_or(|p| p.is_empty() || p == "unconfined") {
                differ(
                    "the AppArmor profile",
                    "a profile other than `unconfined`, as AppArmor is enabled".into(),
                    found(&container.apparmor_profile),
                );
            }
        }
        Some(false) => {
            if profile != Some("") {
                differ(
                    "the AppArmor profile",
                    "none, as AppArmor is not enabled for the runtime".into(),
                    found(&container.apparmor_profile),
                );
            }
        }
        None => differ(
            "the AppArmor profile",
            "`info` to say whether AppArmor is enabled".into(),
            "nothing".into(),
        ),
    }

    let label = container.process_label.as_deref();
    match security.selinux_enabled {
        Some(true) => {
            if label.and_then(|l| l.split(':').nth(2)) != Some(SELINUX_TYPE) {
                differ(
                    "the process label",
                    format!("the type `{SELINUX_TYPE}`, as SELinux is enabled"),
                    found(&container.process_label),
                );
            }
        }
        Some(false) => {
            if label != Some("") {
                differ(
                    "the process label",
                    "none, as SELinux is not enabled".into(),
                    found(&container.process_label),
                );
            }
        }
        None => differ(
            "the process label",
            "`info` to say whether SELinux is enabled".into(),
            "nothing".into(),
        ),
    }

    let mut wanted: BTreeMap<String, String> = ANNOTATIONS
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    if setup {
        wanted.insert(CONF_CANARY_KEY.to_owned(), CONF_CANARY_VALUE.to_owned());
    }
    let stop_timeout = spec::stop_timeout_secs(plan);
    let annotations_right = config.annotations.as_ref().is_some_and(|found| {
        wanted.iter().all(|(k, v)| found.get(k) == Some(v))
            && found.iter().all(|(k, v)| {
                wanted.contains_key(k) || derived_annotation_right(k, v, stop_timeout)
            })
    });
    if !annotations_right {
        differ(
            "the annotations",
            format!(
                "{}, and of {} only what says the plan's stop signal and timeout",
                shown(&wanted),
                DERIVED_ANNOTATIONS.join(" and ")
            ),
            found(&config.annotations),
        );
    }

    let timezone_right = config.timezone.as_deref().is_none_or(str::is_empty);
    if !timezone_right {
        differ("the time zone", "none".into(), found(&config.timezone));
    }

    // The body's fields, in its order.
    if container.name != plan.name {
        differ("the name", plan.name.clone(), shown(&container.name));
    }
    if container.image != plan.image_id {
        differ("the image", plan.image_id.clone(), shown(&container.image));
    }
    let entrypoint_right = match &config.entrypoint {
        Some(Value::String(e)) => e == SHIM_PATH,
        Some(Value::Array(e)) => e.as_slice() == [json!(SHIM_PATH)],
        _ => false,
    };
    if !entrypoint_right {
        differ(
            "the entrypoint",
            format!("`{SHIM_PATH}` alone"),
            found(&config.entrypoint),
        );
    }
    if config.cmd.as_ref() != Some(&plan.shim_args)
        || container.args.as_ref() != Some(&plan.shim_args)
    {
        differ(
            "the command",
            shown(&plan.shim_args),
            format!("{} and {}", found(&config.cmd), found(&container.args)),
        );
    }
    if !env_right(&config.env, plan, &container.id) {
        differ(
            "the environment",
            format!(
                "`PATH`, `LANG` and `HOME` ({}) of the plan, and only {} added (the short id)",
                spec::home_of(plan),
                ADDED_ENV.join(" and ")
            ),
            // Values are not shown: only the names.
            match &config.env {
                Some(env) => shown(
                    env.iter()
                        .map(|e| e.split('=').next().unwrap_or_default())
                        .collect::<Vec<_>>(),
                ),
                None => "nothing".into(),
            },
        );
    }
    let user = format!("{}:{}", plan.user.0, plan.user.1);
    if config.user != user {
        differ("the user", user, shown(&config.user));
    }
    let work_dir = plan.work_dir.to_string_lossy();
    if config.working_dir.as_deref() != Some(&*work_dir) {
        differ(
            "the working directory",
            work_dir.into_owned(),
            found(&config.working_dir),
        );
    }
    let wanted_caps: BTreeSet<String> = if plan.role == Role::Maint {
        MAINT_CAPABILITIES
            .iter()
            .map(|c| format!("CAP_{c}"))
            .collect()
    } else {
        BTreeSet::new()
    };
    if caps(&container.bounding_caps).as_ref() != Some(&wanted_caps)
        || caps(&container.effective_caps).as_ref() != Some(&wanted_caps)
    {
        differ(
            "the capabilities",
            format!("exactly {} in both sets", shown(&wanted_caps)),
            format!(
                "bounding {}, effective {}",
                found(&container.bounding_caps),
                found(&container.effective_caps)
            ),
        );
    }
    if container.oci_runtime.as_deref() != Some(OCI_RUNTIME) {
        differ(
            "the OCI runtime",
            OCI_RUNTIME.into(),
            found(&container.oci_runtime),
        );
    }
    let umask = spec::umask_of(plan);
    if config.umask.as_deref() != Some(umask) {
        differ("the umask", umask.into(), found(&config.umask));
    }
    if config.healthcheck.as_ref().map(|h| &h["Test"]) != Some(&json!(["NONE"])) {
        differ(
            "the health check",
            "none (`[\"NONE\"]`)".into(),
            found(&config.healthcheck),
        );
    }
    if config.tty != Some(false) {
        differ("the terminal", "none".into(), found(&config.tty));
    }
    if config.open_stdin != Some(false) {
        differ("standard input", "closed".into(), found(&config.open_stdin));
    }
    let mut wanted_labels = plan.labels.clone();
    wanted_labels.insert(ROLE_LABEL.into(), plan.role.as_str().into());
    let labels_right = wanted_labels
        .iter()
        .all(|(k, v)| config.labels.get(k) == Some(v))
        && config
            .labels
            .keys()
            .filter(|k| k.starts_with(LABEL_PREFIX))
            .all(|k| wanted_labels.contains_key(k));
    if !labels_right {
        differ(
            "the labels",
            format!("exactly the plan's under `{LABEL_PREFIX}`"),
            shown(&config.labels),
        );
    }
    if config.stop_signal != Some(json!(STOP_SIGNAL)) {
        differ(
            "the stop signal",
            STOP_SIGNAL.to_string(),
            found(&config.stop_signal),
        );
    }
    if config.stop_timeout != Some(stop_timeout) {
        differ(
            "the stop timeout",
            stop_timeout.to_string(),
            found(&config.stop_timeout),
        );
    }

    match &container.host_config {
        None => differ(
            "the container's `HostConfig`",
            "the answer to hold it".into(),
            "nothing".into(),
        ),
        Some(host) => {
            if host.privileged != Some(false) {
                differ(
                    "privilege",
                    "not privileged".into(),
                    found(&host.privileged),
                );
            }
            // The groups of the volumes and no other; without volumes, none,
            // whether the answer says so or leaves them out.
            let groups = plan.volumes.groups();
            let same = match &host.group_add {
                None => groups.is_empty(),
                Some(added) => {
                    let mut added: Vec<Option<u32>> =
                        added.iter().map(|g| g.parse().ok()).collect();
                    added.sort_unstable();
                    added.iter().copied().eq(groups.iter().copied().map(Some))
                }
            };
            if !same {
                differ(
                    "the groups",
                    format!("besides its own, exactly {}", shown(&groups)),
                    found(&host.group_add),
                );
            }
            let options = host.security_opt.as_deref();
            if options != Some(&["no-new-privileges".to_owned()][..]) {
                differ(
                    "the security options",
                    "exactly `no-new-privileges`".into(),
                    found(&host.security_opt),
                );
            }
            if host.readonly_rootfs != Some(true) {
                differ(
                    "the read-only root",
                    "true".into(),
                    found(&host.readonly_rootfs),
                );
            }
            for (what, wanted, got) in [
                ("the user namespace", "", &host.userns_mode),
                ("the process namespace", "private", &host.pid_mode),
                ("the IPC namespace", "shareable", &host.ipc_mode),
                ("the host-name namespace", "private", &host.uts_mode),
                ("the cgroup namespace", "private", &host.cgroup_mode),
                ("the cgroups mode", "default", &host.cgroups),
                (
                    "the network",
                    match plan.network {
                        Net::None => "none",
                        Net::Pasta => "pasta",
                    },
                    &host.network_mode,
                ),
            ] {
                if got.as_deref() != Some(wanted) {
                    differ(what, format!("`{wanted}`"), found(got));
                }
            }
            let init_right = host.init.is_none_or(|init| !init);
            if !init_right || container.path.as_deref() != Some(SHIM_PATH) {
                differ(
                    "the first process",
                    format!("`{SHIM_PATH}`, with no init"),
                    format!("{} (init {})", found(&container.path), found(&host.init)),
                );
            }
            if !host
                .restart_policy
                .as_ref()
                .and_then(|r| r.name.as_deref())
                .is_some_and(|n| n == "no")
            {
                differ(
                    "the restart policy",
                    "`no`".into(),
                    found(&host.restart_policy),
                );
            }
            if host.auto_remove != Some(false) {
                differ(
                    "removal",
                    "not removed on exit".into(),
                    found(&host.auto_remove),
                );
            }
            let shm = i64::try_from(SHM_BYTES).unwrap_or(i64::MAX);
            if host.shm_size != Some(shm) {
                differ(
                    "the shared memory size",
                    shm.to_string(),
                    found(&host.shm_size),
                );
            }
            if host.log_config.as_ref().and_then(|l| l.kind.as_deref()) != Some("none") {
                differ("the log driver", "`none`".into(), found(&host.log_config));
            }
            let no_bindings = match &host.port_bindings {
                Some(Value::Null) => true,
                Some(Value::Object(m)) => m.is_empty(),
                _ => false,
            };
            if !no_bindings || host.publish_all_ports != Some(false) {
                differ(
                    "the published ports",
                    "none".into(),
                    format!(
                        "{} (all {})",
                        found(&host.port_bindings),
                        found(&host.publish_all_ports)
                    ),
                );
            }
            let dns: Vec<String> = match plan.network {
                Net::None => Vec::new(),
                Net::Pasta => vec![DNS_ADDRESS.to_owned()],
            };
            if host.dns.as_ref() != Some(&dns) {
                differ("the name servers", shown(&dns), found(&host.dns));
            }
            if host.dns_search.as_deref() != Some(&[".".to_owned()][..]) {
                differ(
                    "the search domains",
                    "`.` alone".into(),
                    found(&host.dns_search),
                );
            }
            if host.extra_hosts.as_ref().is_none_or(|h| !h.is_empty()) {
                differ("the extra hosts", "none".into(), found(&host.extra_hosts));
            }

            let limits = &plan.limits;
            let as_i64 = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
            for (what, wanted, got) in [
                ("the memory limit", as_i64(limits.memory_bytes), host.memory),
                (
                    "the memory and swap limit",
                    as_i64(limits.memory_bytes),
                    host.memory_swap,
                ),
                ("the CPU quota", as_i64(limits.cpu_quota), host.cpu_quota),
                ("the process limit", as_i64(limits.pids), host.pids_limit),
                (
                    "the OOM score",
                    i64::from(OOM_SCORE_ADJ),
                    host.oom_score_adj,
                ),
            ] {
                if got != Some(wanted) {
                    differ(what, wanted.to_string(), found(&got));
                }
            }
            if host.cpu_period != Some(CPU_PERIOD) {
                differ(
                    "the CPU period",
                    CPU_PERIOD.to_string(),
                    found(&host.cpu_period),
                );
            }
            // Go writes a limit as a signed number: no limit is -1.
            let signed = |n: u64| i64::try_from(n).unwrap_or(-1);
            let wanted_ulimits: BTreeMap<&str, i64> = BTreeMap::from([
                ("RLIMIT_NOFILE", signed(service.open_files)),
                ("RLIMIT_NPROC", signed(service.processes)),
            ]);
            let ulimits_right = host.ulimits.as_ref().is_some_and(|list| {
                list.len() == wanted_ulimits.len()
                    && list.iter().all(|u| {
                        wanted_ulimits
                            .get(u.name.as_str())
                            .is_some_and(|&n| u.soft == n && u.hard == n)
                    })
            });
            if !ulimits_right {
                differ(
                    "the limits on open files and processes",
                    format!(
                        "exactly {} as soft and hard, the runtime service's own",
                        shown(&wanted_ulimits)
                    ),
                    found(&host.ulimits),
                );
            }
            let sysctls_right = host.sysctls.as_ref().is_none_or(BTreeMap::is_empty);
            if !sysctls_right {
                differ("the sysctls", "none".into(), found(&host.sysctls));
            }
            if host.devices.as_ref().is_none_or(|d| !d.is_empty()) {
                differ("the devices", "none".into(), found(&host.devices));
            }
            if !tmpfs_right(host.tmpfs.as_ref(), plan) {
                let masked = spec::masks_of(plan);
                let masks = if masked.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", and each of {} masked: `ro`, `noexec`, mode 0755, of {ROOT_MASK_BYTES} \
                         bytes, nothing copied up",
                        masked.join(" and ")
                    )
                };
                differ(
                    "the memory-backed mounts",
                    format!(
                        "`/tmp` of {} bytes, `nosuid` and `nodev`{masks}; no other",
                        plan.tmp_bytes
                    ),
                    found(&host.tmpfs),
                );
            }
        }
    }

    if let Some(problem) = mounts_differ(container, plan) {
        differ(
            "the mounts",
            "the shim's and the plan's binds alone, each as writable as the plan says, \
             `nosuid`, `nodev`, `rprivate`"
                .into(),
            problem,
        );
    }
    out
}

/// `HostConfig.Tmpfs`: exactly `/tmp` and each place the plan has masked
/// ([`spec::masks_of`]), each with its options.
fn tmpfs_right(tmpfs: Option<&BTreeMap<String, String>>, plan: &ContainerPlan) -> bool {
    let Some(tmpfs) = tmpfs else {
        return false;
    };
    let masks = spec::masks_of(plan);
    if tmpfs.len() != 1 + masks.len() {
        return false;
    }
    let one_size = |options: &[&str], bytes: u64| {
        let sizes: Vec<&&str> = options.iter().filter(|o| o.starts_with("size=")).collect();
        sizes == [&format!("size={bytes}").as_str()]
    };
    let tmp_right = tmpfs.get("/tmp").is_some_and(|options| {
        let options: Vec<&str> = options.split(',').collect();
        one_size(&options, plan.tmp_bytes)
            && options.contains(&"nosuid")
            && options.contains(&"nodev")
            && options.contains(&"rw")
            && !options
                .iter()
                .any(|o| *o == "ro" || *o == "exec" || *o == "suid" || *o == "dev")
    });
    tmp_right
        && masks.iter().all(|root| {
            tmpfs.get(*root).is_some_and(|options| {
                let options: Vec<&str> = options.split(',').collect();
                let modes: Vec<&&str> = options.iter().filter(|o| o.starts_with("mode=")).collect();
                one_size(&options, ROOT_MASK_BYTES)
                    && MASK_OPTIONS.iter().all(|o| options.contains(o))
                    && (modes == [&"mode=0755"] || modes == [&"mode=755"])
                    && !options
                        .iter()
                        .any(|o| matches!(*o, "rw" | "exec" | "suid" | "dev" | "tmpcopyup"))
            })
        })
}

/// `PATH`, `LANG` and `HOME` exactly the plan's ([`spec::home_of`]) and
/// `HOSTNAME` the short id of `id`, and no other name; each name once.
fn env_right(env: &Option<Vec<String>>, plan: &ContainerPlan, id: &str) -> bool {
    let Some(env) = env else {
        return false;
    };
    let mut seen = BTreeMap::new();
    for entry in env {
        let Some((name, value)) = entry.split_once('=') else {
            return false;
        };
        if seen.insert(name, value).is_some() {
            return false;
        }
    }
    let lang = plan.image_env.lang.as_deref();
    let home = spec::home_of(plan);
    let short = id.get(..SHORT_ID);
    seen.get("PATH") == Some(&plan.image_env.path.as_str())
        && seen.get("LANG").copied() == lang
        && seen.get("HOME") == Some(&home.as_str())
        && short.is_some()
        && seen.get("HOSTNAME").copied() == short
        && seen
            .keys()
            .all(|k| ["PATH", "LANG", "HOME"].contains(k) || ADDED_ENV.contains(k))
}

/// What is wrong with the mounts, if anything.
fn mounts_differ(container: &ContainerInspect, plan: &ContainerPlan) -> Option<String> {
    type Bind = (String, String, bool);
    let mut wanted: BTreeSet<Bind> = BTreeSet::from([(SHIM_PATH.into(), SHIM_PATH.into(), false)]);
    for mount in &plan.mounts {
        wanted.insert((
            mount.source.to_string_lossy().into_owned(),
            mount.target.to_string_lossy().into_owned(),
            mount.writable,
        ));
    }
    let Some(mounts) = &container.mounts else {
        return Some("nothing".into());
    };
    let mut made: BTreeSet<Bind> = BTreeSet::new();
    let mut other = Vec::new();
    for mount in mounts {
        let options_right = mount.options.as_ref().is_some_and(|o| {
            o.iter().any(|x| x == "nosuid")
                && o.iter().any(|x| x == "nodev")
                && !o.iter().any(|x| x == "suid" || x == "dev" || x == "exec")
        }) && mount.propagation.as_deref() == Some("rprivate");
        match (&mount.kind, &mount.source, &mount.destination, mount.rw) {
            (Some(kind), Some(source), Some(target), Some(rw))
                if kind == "bind" && options_right =>
            {
                if !made.insert((source.clone(), target.clone(), rw)) {
                    other.push(mount);
                }
            }
            _ => other.push(mount),
        }
    }
    let missing: Vec<&Bind> = wanted.difference(&made).collect();
    let extra: Vec<&Bind> = made.difference(&wanted).collect();
    if missing.is_empty() && extra.is_empty() && other.is_empty() {
        return None;
    }
    Some(format!(
        "missing {}, also {}",
        shown(&missing),
        shown((&extra, &other))
    ))
}
