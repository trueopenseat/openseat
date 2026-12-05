//! What the runtime made, compared with the plan (C113(3)).
//!
//! The create body pins every field an explicit value can pin
//! ([`crate::podman::spec`]). What no value of the body can pin comes from
//! `containers.conf`: the AppArmor profile, SELinux labelling, annotations,
//! devices and volumes the file adds, limits of other kinds, the time
//! zone. The set-up writes the only file Podman reads (C113(1), piece
//! 4.3-E); [`differences`] is the second line. Piece 4.3-F calls it with
//! the container's `inspect` answer, the runtime's `info` answer and the
//! plan, after the create and before the start, and refuses to start a
//! container for which it reports anything (and deletes it).
//!
//! What it cannot see, in Podman 4.9:
//!
//! *   Sysctls: an inspect answer never holds `containers.conf`'s
//!     `default_sysctls`. Podman accepts only sysctls of namespaces
//!     (`net.*`, `fs.mqueue.*`, IPC's `kernel.*`), and every namespace is
//!     the container's own, so a sysctl reaches nothing outside it.
//!     [`differences`] still reports any sysctl an answer holds.
//! *   Where a mount lands: `Mounts` shows each target as the body wrote
//!     it, not as resolved in the image's root (see `spec`, "The mount
//!     check is lexical").

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::podman::api::{ContainerInspect, Info};
use crate::podman::spec::{CPU_PERIOD, ContainerPlan, OOM_SCORE_ADJ, SHIM_PATH};

/// The annotations of a container of the Hub's, exactly: Podman's own two
/// (the stop signal is the body's, 15). Any other comes from
/// `containers.conf` or a later Podman, and is reported. Podman 4.9 never
/// copies an image's annotations.
pub const ANNOTATIONS: [(&str, &str); 2] = [
    ("io.container.manager", "libpod"),
    ("org.opencontainers.image.stopSignal", "15"),
];

/// The SELinux type of a container's processes where SELinux is enforced:
/// container-selinux's confined type.
pub const SELINUX_TYPE: &str = "container_t";

/// The limits a container has, exactly: those of `spec::RLIMITS`, as an
/// inspect answer names them.
pub const ULIMITS: [&str; 2] = ["RLIMIT_NOFILE", "RLIMIT_NPROC"];

/// One way the container differs from the plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    /// What differs, in words.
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

/// Every way `container` differs from what `plan` asked for and from what
/// the host enforces as `info` says it; empty when nothing does.
///
/// *   the AppArmor profile: none where AppArmor is not enabled for the
///     runtime (always so for a rootless Podman), a profile other than
///     `unconfined` where it is;
/// *   the process label: none where SELinux is not enabled, of the type
///     [`SELINUX_TYPE`] where it is;
/// *   the annotations: exactly [`ANNOTATIONS`];
/// *   the time zone: none;
/// *   the limits: memory and memory with swap, CPU quota and period,
///     processes, the OOM score, and the limits on open files and
///     processes ([`ULIMITS`], each soft equal to hard) and no other;
/// *   no sysctl, no device, not privileged;
/// *   the mounts: the shim's and the plan's binds and no other, each as
///     writable as the plan says; `/tmp` alone as memory, of the plan's
///     size.
///
/// What `info` does not say (whether AppArmor or SELinux is enabled) is a
/// difference, never taken as "not enabled".
pub fn differences(
    container: &ContainerInspect,
    info: &Info,
    plan: &ContainerPlan,
) -> Vec<Difference> {
    let mut out = Vec::new();
    let mut differ = |what: &'static str, wanted: String, found: String| {
        out.push(Difference {
            what,
            wanted,
            found,
        })
    };
    let security = &info.host.security;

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

    let wanted: BTreeMap<String, String> = ANNOTATIONS
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    if container.config.annotations.as_ref() != Some(&wanted) {
        differ(
            "the annotations",
            shown(&wanted),
            found(&container.config.annotations),
        );
    }

    if container
        .config
        .timezone
        .as_deref()
        .is_some_and(|z| !z.is_empty())
    {
        differ(
            "the time zone",
            "none".into(),
            found(&container.config.timezone),
        );
    }

    match &container.host_config {
        None => differ(
            "the container's `HostConfig`",
            "the answer to hold it".into(),
            "nothing".into(),
        ),
        Some(host) => {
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
            let ulimits_right = host.ulimits.as_ref().is_some_and(|list| {
                let names: BTreeSet<&str> = list.iter().map(|u| u.name.as_str()).collect();
                list.len() == ULIMITS.len()
                    && names == ULIMITS.iter().copied().collect()
                    && list.iter().all(|u| u.soft == u.hard && u.hard != 0)
            });
            if !ulimits_right {
                differ(
                    "the limits on open files and processes",
                    format!(
                        "exactly {}, each soft equal to hard (the runtime service's own)",
                        ULIMITS.join(" and ")
                    ),
                    found(&host.ulimits),
                );
            }
            if host.sysctls.as_ref().is_some_and(|s| !s.is_empty()) {
                differ("the sysctls", "none".into(), found(&host.sysctls));
            }
            if host.devices.as_ref().is_none_or(|d| !d.is_empty()) {
                differ("the devices", "none".into(), found(&host.devices));
            }
            if host.privileged != Some(false) {
                differ(
                    "privilege",
                    "not privileged".into(),
                    found(&host.privileged),
                );
            }
            let tmp_right = host.tmpfs.as_ref().is_some_and(|t| {
                t.len() == 1
                    && t.get("/tmp").is_some_and(|options| {
                        let sizes: Vec<&str> = options
                            .split(',')
                            .filter(|o| o.starts_with("size="))
                            .collect();
                        sizes == [format!("size={}", plan.tmp_bytes)]
                    })
            });
            if !tmp_right {
                differ(
                    "the memory-backed mounts",
                    format!("`/tmp` alone, of {} bytes", plan.tmp_bytes),
                    found(&host.tmpfs),
                );
            }
        }
    }

    type Bind = (String, String, bool);
    let mut wanted: BTreeSet<Bind> = BTreeSet::from([(SHIM_PATH.into(), SHIM_PATH.into(), false)]);
    for mount in &plan.mounts {
        wanted.insert((
            mount.source.to_string_lossy().into_owned(),
            mount.target.to_string_lossy().into_owned(),
            mount.writable,
        ));
    }
    match &container.mounts {
        None => differ("the mounts", shown(&wanted), "nothing".into()),
        Some(mounts) => {
            let mut made: BTreeSet<Bind> = BTreeSet::new();
            let mut other = Vec::new();
            for mount in mounts {
                match (&mount.kind, &mount.source, &mount.destination, mount.rw) {
                    (Some(kind), Some(source), Some(target), Some(rw)) if kind == "bind" => {
                        if !made.insert((source.clone(), target.clone(), rw)) {
                            other.push(mount);
                        }
                    }
                    _ => other.push(mount),
                }
            }
            let missing: Vec<&Bind> = wanted.difference(&made).collect();
            let extra: Vec<&Bind> = made.difference(&wanted).collect();
            if !missing.is_empty() {
                differ(
                    "the mounts",
                    "every bind of the plan, as writable as it says".into(),
                    format!("these missing: {}", shown(&missing)),
                );
            }
            if !extra.is_empty() || !other.is_empty() {
                differ(
                    "the mounts",
                    "no bind but the shim's and the plan's".into(),
                    format!("also {}", shown((&extra, &other))),
                );
            }
        }
    }
    out
}
