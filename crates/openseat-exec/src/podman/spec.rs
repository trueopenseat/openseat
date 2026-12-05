//! The body of the call that makes a container (C93, §3 "The create
//! call").
//!
//! The body is the container's whole sandbox. Every field of §3's table is
//! set here, for every role, to the value the table gives; nothing is left
//! to the runtime's default unless the table says so (`userns` and
//! `idmappings`, which stay at the rootless user's own namespace and are
//! therefore absent). [`FIELDS`] lists the fields a body may hold, and a
//! body holds exactly those.
//!
//! What comes from elsewhere (names, paths, the image's id, labels, the
//! image's `PATH` and `LANG`, the shim's arguments) is checked first and
//! then placed as a JSON value of its own. Nothing is ever formatted into
//! JSON text or into an option string, so no value can add a field, a
//! mount, a device, a capability or an option. The only option strings
//! made from a number are the user (`<uid>:<gid>`) and the size of `/tmp`
//! (`size=<bytes>`).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

/// Where the package installs the shim, and where every container sees it.
pub const SHIM_PATH: &str = "/usr/lib/openseat/shim";

/// The Hub's system-call filter (C101), read by the runtime.
pub const SECCOMP_PATH: &str = "/usr/lib/openseat/seccomp.json";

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

/// The prefix of every label of the Hub's (C93).
pub const LABEL_PREFIX: &str = "openseat.";

/// The label that holds the role; set from [`ContainerPlan::role`] only.
pub const ROLE_LABEL: &str = "openseat.role";

/// The label that holds the Hub's installation id; every plan must give it.
pub const HUB_LABEL: &str = "openseat.hub";

/// The fields a create body holds: every one of them, and no other.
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
    "no_new_privileges",
    "seccomp_policy",
    "seccomp_profile_path",
    "read_only_filesystem",
    "read_only_tmpfs",
    "umask",
    "netns",
    "network_options",
    "dns_server",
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
    "remove",
];

/// What a container is for. It decides the shim's mode, the user, the
/// capabilities and whether a network is allowed.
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

/// One bind mount.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub source: PathBuf,
    pub target: PathBuf,
    pub writable: bool,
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
/// The longest label value, image variable and shim argument accepted.
const MAX_VALUE: usize = 4096;
const MAX_LABEL_KEY: usize = 128;
const MAX_LABELS: usize = 64;
const MAX_MOUNTS: usize = 64;
const MAX_SHIM_ARGS: usize = 4096;
const MAX_SHIM_ARG: usize = 128 * 1024;
/// The longest container name the runtime accepts.
const MAX_NAME: usize = 253;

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

fn check_label_key(key: &str) -> Result<(), PlanError> {
    let rest = key.strip_prefix(LABEL_PREFIX).unwrap_or("");
    let good = !rest.is_empty()
        && key.len() <= MAX_LABEL_KEY
        && rest.split('.').all(|part| {
            part.bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        });
    if good {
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
    if let Some(lang) = &plan.image_env.lang {
        check_value(lang, "env", MAX_VALUE)?;
    }
    if plan.mounts.len() > MAX_MOUNTS {
        return Err(refuse("mounts", format!("more than {MAX_MOUNTS} mounts")));
    }
    let mut targets: Vec<String> = Vec::new();
    for mount in &plan.mounts {
        clean_path(&mount.source, "mounts")?;
        let target = clean_path(&mount.target, "mounts")?;
        if target == "/" {
            return Err(refuse("mounts", "nothing is mounted on `/`"));
        }
        for reserved in RESERVED_TARGETS {
            if within(&target, reserved) || within(reserved, &target) {
                return Err(refuse(
                    "mounts",
                    format!("{} would cover or lie inside `{reserved}`", shown(&target)),
                ));
            }
        }
        if targets.contains(&target) {
            return Err(refuse(
                "mounts",
                format!("{} is mounted twice", shown(&target)),
            ));
        }
        targets.push(target);
    }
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
    for (key, value) in &plan.labels {
        check_label_key(key)?;
        if key == ROLE_LABEL {
            return Err(refuse(
                "labels",
                format!("`{ROLE_LABEL}` is set from the role"),
            ));
        }
        check_value(value, "labels", MAX_VALUE)?;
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
    if plan.shim_args.len() > MAX_SHIM_ARGS {
        return Err(refuse(
            "command",
            format!("more than {MAX_SHIM_ARGS} arguments"),
        ));
    }
    for arg in &plan.shim_args {
        if arg.len() > MAX_SHIM_ARG {
            return Err(refuse(
                "command",
                format!("an argument is longer than {MAX_SHIM_ARG} bytes"),
            ));
        }
        if arg.contains('\0') {
            return Err(refuse("command", "an argument holds a NUL byte"));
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
    if plan.stop_timeout > Duration::from_secs(24 * 3600) {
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
/// [`FIELDS`], each with the value §3's table gives (C93).
pub fn create_body(plan: &ContainerPlan) -> Result<Value, PlanError> {
    check(plan)?;

    let mut env = Map::new();
    env.insert("PATH".into(), Value::String(plan.image_env.path.clone()));
    if let Some(lang) = &plan.image_env.lang {
        env.insert("LANG".into(), Value::String(lang.clone()));
    }

    let mut labels = Map::new();
    for (key, value) in &plan.labels {
        labels.insert(key.clone(), Value::String(value.clone()));
    }
    labels.insert(ROLE_LABEL.into(), Value::String(plan.role.as_str().into()));

    let mut mounts = vec![bind(SHIM_PATH, SHIM_PATH, false)];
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
    let stop_timeout =
        plan.stop_timeout.as_secs() + u64::from(plan.stop_timeout.subsec_nanos() > 0);

    Ok(json!({
        "name": plan.name,
        "image": plan.image_id,
        "entrypoint": [SHIM_PATH],
        "command": plan.shim_args,
        "unsetenvall": true,
        "env": env,
        "env_host": false,
        "httpproxy": false,
        "user": format!("{}:{}", plan.user.0, plan.user.1),
        "work_dir": plan.work_dir.to_str().unwrap_or_default(),
        "cap_drop": ["ALL"],
        "cap_add": cap_add,
        "no_new_privileges": true,
        "seccomp_policy": "default",
        "seccomp_profile_path": SECCOMP_PATH,
        "read_only_filesystem": true,
        "read_only_tmpfs": false,
        "umask": "0077",
        "netns": netns,
        "network_options": network_options,
        "dns_server": dns_server,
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
        "remove": false,
    }))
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
}
