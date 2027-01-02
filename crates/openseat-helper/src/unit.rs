//! The unit templates for instances, builds and probes: the sandbox, in
//! one place.
//!
//! Each group of properties was run against systemd 255 of Ubuntu 24.04
//! (experiments E1 to E7, E11; `docs/research/experiments-systemd.md` in
//! the specification repository), in private PID and mount namespaces of
//! a virtual machine and, by the host tests in CI, on a normally booted
//! Ubuntu 24.04. The host tests also run them against systemd 252 (Rocky
//! Linux 9) and 257 (Debian 13), in containers; `docs/platforms.md` says
//! what that shows. The units are built once, for the newest systemd the
//! helper knows; `PROPERTIES` says which systemd knows each property
//! first, and `for_systemd` leaves out what the running one does not
//! know. `request::Helper::probe` measures on each host what really
//! holds there.
//!
//! *   Identity: a numeric user and group chosen by the helper, with an
//!     account written by `users` (E6). Verified.
//! *   Filesystem: an empty root (`TemporaryFileSystem=/`) plus the listed
//!     paths, so `/run/dbus` and the data directory are absent (E2).
//!     Verified.
//! *   Environment: not a property at all. The unit's standard input is
//!     the Hub's environment file, opened by the helper without following
//!     a link, and the unit's first program is this helper's `launch`
//!     command, which reads it and then runs the application (E1).
//!     Verified.
//! *   Directories: systemd mounts them by name, and the Hub's user can
//!     change the names. So the helper's own program, which is the first
//!     of every unit, compares what was mounted with the directories the
//!     helper checked, and runs nothing where they differ; see `mounted`.
//!     Verified with a real race (`tests/host_systemd.rs`).
//! *   Socket: the instance's runtime directory is the only writable path
//!     outside its data and temporary directories; a default access list
//!     there plus `UMask=0007` lets the Hub open the socket (E3). Verified.
//! *   Network: every unit has a network namespace of its own. For
//!     `network = deny` and for builds it is empty. For `network = allow`
//!     it is a named namespace that `pasta` (package `passt`) connects to
//!     the outside, outbound only; see `network` and `instance_network`.
//!     A port a unit binds and an abstract Unix socket it opens exist in
//!     its own namespace only. A build reaches its proxy through a relay
//!     to a Unix socket; see `build`.
//! *   Limits: cgroup CPU, memory and process limits (E5). Enforced only
//!     where the host's control groups have the controllers; seen
//!     enforced on a normally booted Ubuntu 24.04 by the host tests.
//! *   System calls: the `@system-service` allow-list (E7). Verified with
//!     FastAPI, numpy, pandas and Shiny for Python.
//! *   Output: appended to a log file the helper opened; the Hub can
//!     rotate it by copying and truncating (E11).
//! *   Temporary files: private, memory-backed, size-limited (E11).

use crate::files::Owner;
use crate::unit_elixir::{self, ElixirUnit};
use crate::watch::Kind;
use openseat_types::helper_protocol::{
    Procedure, RUN_STOP_TIME, RUST_CRATES, RUST_CRATES_CONFIG, RUST_PLACES, RUST_SCRATCH,
    RustCache, RustPhase, RustStart, UNIT_STOP_TIME, check_elixir_start, check_rust_start,
};
use openseat_types::id::{BuildId, InstanceId, VolumeId};
use openseat_types::paths::Prefix;
use openseat_types::settings::Network;
use openseat_types::spec::Limits;
use std::net::IpAddr;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zbus::zvariant;

/// A path made visible inside a unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bind {
    pub source: String,
    pub destination: String,
    /// Whether a missing source is skipped instead of failing the unit.
    pub optional: bool,
}

impl Bind {
    fn same(path: &Path) -> Self {
        let text = path.to_string_lossy().into_owned();
        Self {
            source: text.clone(),
            destination: text,
            optional: false,
        }
    }

    fn optional(path: &str) -> Self {
        Self {
            source: path.to_owned(),
            destination: path.to_owned(),
            optional: true,
        }
    }
}

/// A directory the helper opened without following a link, where the unit
/// sees it, and the numbers that say which directory it is. systemd mounts
/// it by name, so the unit's first program compares the numbers with what
/// was mounted before it runs anything; see `mounted`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checked<'a> {
    pub path: &'a Path,
    pub device: u64,
    pub inode: u64,
}

/// The `SyslogIdentifier` of every unit whose first program installs the
/// filter of `project_filter`. A unit of a helper before that has none: it
/// goes on without the filter after an upgrade, as the same user as the
/// space's new units.
pub const PROJECT_FILTER_MARK: &str = "openseat-project-filter";

/// A volume a unit sees (GX-25). All of it was read or checked by the
/// caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnitVolume<'a> {
    /// The volume's directory on the host, as the helper opened it.
    pub dir: Checked<'a>,
    /// Where the unit sees it.
    pub target: &'a Path,
    pub read_only: bool,
    /// The volume's group, which the unit gets beside its own.
    pub gid: u32,
}

impl UnitVolume<'_> {
    /// The directory the unit must find at the target.
    fn checked(&self) -> Checked<'_> {
        Checked {
            path: self.target,
            ..self.dir
        }
    }
}

/// Adds the volumes of an instance or a run to its binds. Returns the
/// property with their groups; a unit without volumes has none.
fn mount_volumes(
    volumes: &[UnitVolume<'_>],
    read_only: &mut Vec<Bind>,
    writable: &mut Vec<Bind>,
) -> Option<Property> {
    for volume in volumes {
        let binds = if volume.read_only {
            &mut *read_only
        } else {
            &mut *writable
        };
        binds.push(Bind {
            source: path_text(volume.dir.path),
            destination: path_text(volume.target),
            optional: false,
        });
    }
    let groups = volumes.iter().map(|volume| volume.gid.to_string());
    (!volumes.is_empty()).then(|| prop("SupplementaryGroups", Value::List(groups.collect())))
}

/// The command line of a unit's first program: the helper itself, told
/// which directories the unit must find mounted, and then what to do.
pub(crate) fn checked_program(
    host: &Host,
    checked: &[Checked<'_>],
    rest: Vec<String>,
) -> Vec<String> {
    let mut argv = vec![
        path_text(&host.launcher),
        crate::mounted::COMMAND.to_owned(),
    ];
    argv.extend(checked.iter().map(crate::mounted::argument));
    argv.push("--".to_owned());
    argv.extend(rest);
    argv
}

/// One command of a unit. `flags` are systemd's, as in `ExecStartEx`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exec {
    pub path: String,
    pub argv: Vec<String>,
    pub flags: Vec<String>,
}

/// An address block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Net {
    pub address: IpAddr,
    pub prefix: u8,
}

impl Net {
    pub const fn new(address: IpAddr, prefix: u8) -> Self {
        Self { address, prefix }
    }

    /// One address.
    pub fn host(address: IpAddr) -> Self {
        let prefix = if address.is_ipv4() { 32 } else { 128 };
        Self { address, prefix }
    }
}

/// A file the helper opened and passes to the unit as a descriptor, so
/// that systemd never resolves its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handle {
    /// The environment file, for reading.
    Environment,
    /// The log file, for appending.
    Log,
    /// `/dev/null`, for reading.
    Null,
}

/// The value of a unit property, in the shape systemd takes it over D-Bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Bool(bool),
    I32(i32),
    U32(u32),
    U64(u64),
    List(Vec<String>),
    /// `(bas)`: whether the names are an allow-list, and the names.
    Filter {
        allow: bool,
        names: Vec<String>,
    },
    /// `a(sasas)`.
    Exec(Vec<Exec>),
    /// `a(sasb)`: commands of a property without `Ex`, which has no flags
    /// but whether a failure is ignored. See [`for_systemd`].
    PlainExec(Vec<Exec>),
    /// `a(ssbt)`.
    Binds(Vec<Bind>),
    /// `a(ss)`: path and mount options.
    TmpFs(Vec<(String, String)>),
    /// `a(ss)`: a device path and the access allowed to it.
    Devices(Vec<(String, String)>),
    /// `a(ss)`: the name of a credential and the file systemd reads it
    /// from (`LoadCredential`).
    Credentials(Vec<(String, String)>),
    /// `a(iayu)`.
    Nets(Vec<Net>),
    /// `h`.
    Fd(Handle),
    /// `(bs)`: a security label and whether systemd may go on without it
    /// (the `-` prefix of a unit file).
    Label {
        ignore: bool,
        name: String,
    },
}

/// One unit property.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Property {
    pub name: &'static str,
    pub value: Value,
}

/// A transient unit, ready to be started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub name: String,
    pub properties: Vec<Property>,
}

impl Unit {
    /// The value of a property, when the unit has it exactly once.
    pub fn get(&self, name: &str) -> Option<&Value> {
        let mut found = self.properties.iter().filter(|p| p.name == name);
        let first = found.next()?;
        found.next().is_none().then_some(&first.value)
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.properties.iter().map(|p| p.name).collect()
    }
}

/// The oldest systemd the helper runs on: the one of RHEL 9 and its
/// rebuilds. Below it nothing here was ever run.
pub const MINIMUM_SYSTEMD: u32 = 252;

/// The number of a systemd version from the manager's `Version` property:
/// `255` from `255.4-1ubuntu8`, `252` from `252-79.el9`, `257` from
/// `257.9-1~deb13u1`.
pub fn systemd_version(text: &str) -> Option<u32> {
    let digits: &str = text
        .trim()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap_or("");
    digits.parse().ok().filter(|n| *n > 0)
}

/// Why the helper does not run on this systemd, or `None` when it does.
pub fn systemd_too_old(version_text: &str) -> Option<String> {
    match systemd_version(version_text) {
        Some(version) if version >= MINIMUM_SYSTEMD => None,
        Some(version) => Some(format!(
            "this host runs systemd {version}; the helper needs systemd {MINIMUM_SYSTEMD} or \
             later, because the sandbox of its units was never run on an older one"
        )),
        None => Some(format!(
            "systemd reports the version `{version_text}`, which cannot be read as a number; \
             the helper needs systemd {MINIMUM_SYSTEMD} or later"
        )),
    }
}

/// What a unit loses when a property is left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Without {
    /// Nothing an instance could use: the property only switches off
    /// something that a systemd without the property does not do at all.
    Nothing,
    /// A protection, named here. It is never left out without a word:
    /// the helper says so at its start, and the probe, which attempts
    /// the forbidden action, is what decides whether the host is fit.
    Protection(&'static str),
}

/// One row of the property table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Since {
    pub name: &'static str,
    /// The first systemd that takes the property for a transient unit.
    /// `MINIMUM_SYSTEMD` stands for "that version or an older one".
    pub first: u32,
    pub without: Without,
}

const fn old(name: &'static str) -> Since {
    Since {
        name,
        first: MINIMUM_SYSTEMD,
        // Never left out, so this is never read.
        without: Without::Nothing,
    }
}

/// Every property the helper sets, and the first systemd that knows it.
/// systemd refuses a whole unit for one property it does not know, so a
/// property is sent only to a version that has it; see `for_systemd`.
///
/// The rows with `MINIMUM_SYSTEMD` were accepted by systemd 252 of Rocky
/// Linux 9, 255 of Ubuntu 24.04 and 257 of Debian 13 in the host tests.
/// A new property must be added here (a test fails otherwise), with what
/// a unit loses without it.
pub const PROPERTIES: &[Since] = &[
    old("After"),
    old("AmbientCapabilities"),
    old("AppArmorProfile"),
    old("BindPaths"),
    old("BindReadOnlyPaths"),
    old("BindsTo"),
    old("CPUQuotaPerSecUSec"),
    old("CapabilityBoundingSet"),
    old("Description"),
    old("DeviceAllow"),
    old("DevicePolicy"),
    old("Environment"),
    old("ExecStartEx"),
    old("ExecStartPreEx"),
    // For systemd before 255 only; see `keeps_its_last_step`.
    old("ExecStopPost"),
    old("ExecStopPostEx"),
    old("Group"),
    old("IPAddressAllow"),
    old("IPAddressDeny"),
    old("InaccessiblePaths"),
    old("KeyringMode"),
    old("KillMode"),
    old("LimitCORE"),
    old("LoadCredential"),
    old("LockPersonality"),
    old("MemoryDenyWriteExecute"),
    old("MemoryMax"),
    // systemd 254 began to watch memory pressure and, for that, to bind
    // the unit's own pressure file into its view of the control-group
    // tree, which the helper hides whole. "off" stops that. systemd 252
    // and 253 have neither the property nor the bind.
    Since {
        name: "MemoryPressureWatch",
        first: 254,
        without: Without::Nothing,
    },
    old("MemorySwapMax"),
    old("MountAPIVFS"),
    old("NetworkNamespacePath"),
    old("NoNewPrivileges"),
    old("OOMPolicy"),
    // As `ExecStopPost`.
    old("PermissionsStartOnly"),
    old("PrivateDevices"),
    old("PrivateIPC"),
    old("PrivateNetwork"),
    old("ProcSubset"),
    old("ProtectClock"),
    old("ProtectControlGroups"),
    old("ProtectHostname"),
    old("ProtectKernelLogs"),
    old("ProtectKernelModules"),
    old("ProtectKernelTunables"),
    old("ProtectProc"),
    old("ProtectSystem"),
    old("ReadWritePaths"),
    old("RemainAfterExit"),
    old("RemoveIPC"),
    old("RestrictAddressFamilies"),
    old("RestrictNamespaces"),
    old("RestrictRealtime"),
    old("RestrictSUIDSGID"),
    old("RuntimeMaxUSec"),
    old("SendSIGKILL"),
    old("StandardErrorFileDescriptor"),
    old("StandardInputFileDescriptor"),
    old("StandardOutputFileDescriptor"),
    old("SupplementaryGroups"),
    old("SyslogIdentifier"),
    old("SystemCallArchitectures"),
    old("SystemCallErrorNumber"),
    old("SystemCallFilter"),
    old("TasksMax"),
    old("TemporaryFileSystem"),
    old("TimeoutStartUSec"),
    old("TimeoutStopUSec"),
    old("Type"),
    old("UMask"),
    old("UnsetEnvironment"),
    old("User"),
    old("WorkingDirectory"),
];

/// The unit as a systemd of `version` takes it: without the properties
/// of `table` that this version does not know. The only place where a
/// property is left out. A property the table does not list is kept.
pub fn for_systemd_with(unit: &Unit, version: u32, table: &[Since]) -> Unit {
    let known = |name: &str| {
        table
            .iter()
            .find(|row| row.name == name)
            .is_none_or(|row| row.first <= version)
    };
    Unit {
        name: unit.name.clone(),
        properties: unit
            .properties
            .iter()
            .filter(|property| known(property.name))
            .cloned()
            .collect(),
    }
}

/// `for_systemd_with` and the helper's own table, and a last step that
/// outlives a reload.
pub fn for_systemd(unit: &Unit, version: u32) -> Unit {
    let mut unit = for_systemd_with(unit, version, PROPERTIES);
    if version < KEEPS_EX_COMMANDS {
        keeps_its_last_step(&mut unit);
    }
    unit
}

/// The first systemd that was seen to keep the commands of a transient
/// unit's `Ex` properties over a reload (Ubuntu 24.04). 252 does not; 253
/// and 254 were not tried and get what 252 gets, which every version takes.
const KEEPS_EX_COMMANDS: u32 = 255;

/// systemd 252 writes `ExecStopPostEx=` into the file of a transient unit,
/// which is no key of a unit file. After `systemctl daemon-reload`, which
/// any package may call, it reads the file back without the command: a run
/// that was going ended without a result, and its success was told as lost.
/// `ExecStopPost` is written as it must be, but takes no flag. So the step
/// is root's by `PermissionsStartOnly`, which frees the commands around the
/// program, and not the program, from `User`. Unlike with the flag
/// `privileged` the rest of the unit's sandbox holds for it: no capability,
/// and the unit's system-call filter. It needs neither.
///
/// Only for a unit with a user, which is a run's. A network unit's last
/// step needs its flag; where it is lost, the helper removes the namespace
/// (`network_removal`).
fn keeps_its_last_step(unit: &mut Unit) {
    if !unit.names().contains(&"User") {
        return;
    }
    let Some(step) = unit
        .properties
        .iter_mut()
        .find(|property| property.name == "ExecStopPostEx")
    else {
        return;
    };
    if let Value::Exec(commands) = &step.value {
        *step = prop("ExecStopPost", Value::PlainExec(commands.clone()));
        unit.properties
            .push(prop("PermissionsStartOnly", Value::Bool(true)));
    }
}

/// The protections whose property a systemd of `version` does not know:
/// the property and what it protects. The helper warns about each at its
/// start; units are then started without it, and the probe reports what
/// that opens.
pub fn protections_missing_with(
    version: u32,
    table: &[Since],
) -> Vec<(&'static str, &'static str)> {
    table
        .iter()
        .filter(|row| row.first > version)
        .filter_map(|row| match row.without {
            Without::Protection(what) => Some((row.name, what)),
            Without::Nothing => None,
        })
        .collect()
}

/// `protections_missing_with` and the helper's own table.
pub fn protections_missing(version: u32) -> Vec<(&'static str, &'static str)> {
    protections_missing_with(version, PROPERTIES)
}

pub(crate) fn prop(name: &'static str, value: Value) -> Property {
    Property { name, value }
}

fn s(text: impl Into<String>) -> Value {
    Value::Str(text.into())
}

pub(crate) fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// What the helper knows about its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    /// This program's path, which must be visible inside a unit.
    pub launcher: PathBuf,
    /// The host's own addresses, which no instance may connect to.
    pub addresses: Vec<Net>,
    /// Variables of the helper's own environment that builds get too:
    /// what an operator sets on the helper's service at a site whose
    /// network inspects TLS. See `build_variables`.
    pub build_env: Vec<(String, String)>,
    /// The directory the network namespaces of instances are bound in. It
    /// is root's, outside everything the Hub's user can write to: a unit
    /// joins whatever namespace is at the path it is given.
    pub netns_dir: PathBuf,
    /// The `pasta` program: `PASTA`, except in tests.
    pub pasta: PathBuf,
    /// The one prefix this helper owns (C156): the names of the network
    /// units and of their namespaces. It is the configuration's own,
    /// which `Policy::from_config` checks.
    pub prefix: Prefix,
}

/// The program that connects an instance's network namespace to the
/// outside: `pasta`, of the Ubuntu package `passt`.
pub const PASTA: &str = "/usr/bin/pasta";

/// The package an operator installs to get `PASTA`.
pub const PASTA_PACKAGE: &str = "passt";

/// The AppArmor profile `pasta` runs under in a network unit, shipped by
/// the package as `PASTA_APPARMOR_FILE`. Ubuntu 26.04's `passt` confines
/// `/usr/bin/pasta` by a profile of its own that does not let it open a
/// namespace under `/run/openseat-netns` (seen on a host: "Couldn't open
/// network namespace ...: Permission denied"). This one is that profile's
/// rules and the namespace directory. See `network`.
pub const PASTA_APPARMOR_PROFILE: &str = "openseat-pasta";

/// Where the package puts `PASTA_APPARMOR_PROFILE`.
pub const PASTA_APPARMOR_FILE: &str = "/etc/apparmor.d/openseat-pasta";

/// The address instances send their DNS queries to. `pasta` forwards them
/// to the host's own resolver, wherever that listens; the resolver's
/// address itself may be a loopback address (`127.0.0.53` on Ubuntu),
/// which means something else inside an instance's namespace.
pub const DNS_FORWARD: std::net::Ipv4Addr = std::net::Ipv4Addr::new(169, 254, 1, 1);

/// The name of the resolver configuration inside `Host::netns_dir`.
pub const RESOLV_CONF_NAME: &str = "resolv.conf";

impl Host {
    /// The file instances with network access see as `/etc/resolv.conf`.
    pub fn resolv_conf(&self) -> PathBuf {
        self.netns_dir.join(RESOLV_CONF_NAME)
    }
}

/// The resolver configuration of instances with network access: the
/// forwarding address, and the host's own search list and options.
pub fn resolv_conf_text(host_resolv_conf: &str) -> String {
    let mut text = format!(
        "# Written by openseat-helper. Queries go to the host's resolver through pasta.\n\
         nameserver {DNS_FORWARD}\n"
    );
    for line in host_resolv_conf.lines() {
        let line = line.trim();
        let keyword = line.split_whitespace().next().unwrap_or("");
        if matches!(keyword, "search" | "domain" | "options") && line.len() <= 512 {
            text.push_str(line);
            text.push('\n');
        }
    }
    text
}

/// The part of a unit's name that names its network: `i-<instance>` for
/// `P-i-<instance>.service`. Only names of small letters, digits and `-`
/// have one, so the result is always a single plain path part. A name of
/// another prefix has none: the stem of `openseat-ns-t-i-x.service` is not
/// the default prefix's to take (C156(3)).
fn network_stem<'a>(prefix: &Prefix, main_unit: &'a str) -> Option<&'a str> {
    let stem = main_unit
        .strip_prefix(prefix.name().as_str())?
        .strip_prefix('-')?
        .strip_suffix(".service")?;
    let plain = !stem.is_empty()
        && stem.len() <= 100
        && stem
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    // `n-` is a network unit itself; `ns-` is the start of every unit of a
    // namespace, which a prefix without one must not take for its own.
    (plain && !stem.starts_with("n-") && !stem.starts_with("ns-")).then_some(stem)
}

/// The unit that holds the network of `main_unit`:
/// `P-n-i-<instance>.service` for an instance.
pub fn network_unit(prefix: &Prefix, main_unit: &str) -> Option<String> {
    network_stem(prefix, main_unit).map(|stem| format!("{}{stem}.service", prefix.kind_start('n')))
}

/// The unit a network unit belongs to: the reverse of `network_unit`.
pub fn main_unit_of(prefix: &Prefix, network_unit: &str) -> Option<String> {
    let stem = network_unit
        .strip_prefix(prefix.kind_start('n').as_str())?
        .strip_suffix(".service")?;
    let main = format!("{}-{stem}.service", prefix.name());
    network_stem(prefix, &main).is_some().then_some(main)
}

/// Where the network namespace of `main_unit` is bound.
pub fn namespace_path(host: &Host, main_unit: &str) -> Option<PathBuf> {
    network_stem(&host.prefix, main_unit).map(|stem| host.netns_dir.join(stem))
}

/// How the description of a network unit starts. The rest is the path of
/// its namespace, by which a helper knows the units it started itself.
pub const NETWORK_DESCRIPTION: &str = "True Open Seat network namespace ";

/// The memory limit of a network unit. `pasta` uses about 30 MiB.
const NETWORK_MEMORY: u64 = 128 * 1024 * 1024;

/// The addresses no instance may connect to: link-local ones (which
/// include the metadata service of a cloud) and every address of the
/// host. The host's first address needs no rule: inside the namespace it
/// is the namespace's own. Its other addresses do; `pasta` would connect
/// to them from the host.
fn denied_addresses(host: &Host) -> Vec<Net> {
    let mut denied = vec![LINK_LOCAL_V4, LINK_LOCAL_V6];
    for net in &host.addresses {
        if !net.address.is_loopback() && !denied.contains(net) {
            denied.push(*net);
        }
    }
    denied
}

/// The unit that makes and holds the network of an instance with
/// `network = allow` (or of a probe that stands for one): a network
/// namespace of its own, bound at a path, and `pasta` connecting it to the
/// outside.
///
/// *   The namespace is made by `unshare --net=<path>` and removed by
///     `umount --lazy` when the unit stops, however it stops. These two run with
///     root's rights and none of the sandbox below, in the host's mount
///     namespace, because systemd must find the path there.
/// *   `pasta` forwards NO port in either direction (`-t none -u none -T
///     none -U none`): nothing outside the namespace can connect to a
///     port bound inside it, and the namespace cannot reach the host's
///     loopback address. `--no-map-gw`: the gateway's address is the real
///     gateway, not the host. IPv4 always, and IPv6 where the host has a
///     default route for it; `pasta` finds that out itself.
/// *   `pasta` must stay root to enter the namespace (`--runas 0:0`; as
///     `nobody` it cannot open it). It keeps two capabilities, moves
///     itself into an empty mount namespace and installs its own
///     system-call filter. The properties below bound it further. No
///     property that gives the unit a mount namespace can be used:
///     `pasta` then fails to enter the network namespace (tried:
///     `ProtectSystem`, `PrivateTmp`, `PrivateDevices`, `ProtectHome`,
///     `ProtectKernelTunables` and others).
/// *   The address rules apply to `pasta`'s own sockets, which are the
///     instance's way out.
/// *   `pasta` runs under the AppArmor profile `PASTA_APPARMOR_PROFILE`
///     where AppArmor is enabled and the profile is loaded. Where it is
///     not, systemd goes on without it (`-`, `ignore`), and `pasta` runs
///     under whatever profile the host attaches to it. systemd applies a
///     unit's AppArmor profile with the rest of its sandbox, which the root
///     commands above (`+`, `privileged`) run without: the profile is for
///     `pasta`. Not tried on a host with AppArmor: this container has
///     none, and Ubuntu 26.04 was only seen to work with the same rules
///     added by hand to its own `pasta` profile.
///
/// Returns `None` for a unit name that cannot have a network unit.
pub fn network(host: &Host, main_unit: &str) -> Option<Unit> {
    let name = network_unit(&host.prefix, main_unit)?;
    let path = path_text(&namespace_path(host, main_unit)?);
    let root = |program: &str, args: &[&str], ignore: bool| {
        let mut argv = vec![program.to_owned()];
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        let mut flags = vec!["privileged".to_owned(), "no-env-expand".to_owned()];
        if ignore {
            flags.push("ignore-failure".to_owned());
        }
        Exec {
            path: program.to_owned(),
            argv,
            flags,
        }
    };
    let net = format!("--net={path}");
    let program = path_text(&host.pasta);
    let pasta: Vec<String> = [
        &program,
        "--config-net",
        "--netns",
        &path,
        "--runas",
        "0:0",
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
        &DNS_FORWARD.to_string(),
        "--quiet",
    ]
    .iter()
    .map(|a| (*a).to_string())
    .collect();
    use Value::{Bool, U64};
    // CAP_NET_ADMIN (12) to set up the interface, CAP_SYS_ADMIN (21) to
    // enter the namespace.
    let capabilities = (1u64 << 12) | (1u64 << 21);
    let properties = vec![
        prop("Description", s(format!("{NETWORK_DESCRIPTION}{path}"))),
        // pasta goes to the background once the namespace is connected,
        // so "started" means "ready".
        prop("Type", s("forking")),
        prop(
            "ExecStartPreEx",
            Value::Exec(vec![
                // What an earlier unit of this name may have left.
                root("/usr/bin/umount", &["--lazy", &path], true),
                root("/usr/bin/touch", &[&path], false),
                root("/usr/bin/unshare", &[&net, "/usr/bin/true"], false),
            ]),
        ),
        prop(
            "ExecStartEx",
            Value::Exec(vec![Exec {
                path: program.clone(),
                argv: pasta,
                flags: vec!["no-env-expand".to_owned()],
            }]),
        ),
        prop(
            "ExecStopPostEx",
            Value::Exec(vec![
                // Lazy: when pasta ended first, the instance still holds
                // the namespace for a moment and a plain `umount` fails
                // with "target is busy" (seen in the host tests).
                root("/usr/bin/umount", &["--lazy", &path], true),
                root("/usr/bin/rm", &["-f", &path], true),
            ]),
        ),
        prop("StandardInputFileDescriptor", Value::Fd(Handle::Null)),
        prop(
            "AppArmorProfile",
            Value::Label {
                ignore: true,
                name: PASTA_APPARMOR_PROFILE.to_owned(),
            },
        ),
        prop("NoNewPrivileges", Bool(true)),
        prop("CapabilityBoundingSet", U64(capabilities)),
        prop("AmbientCapabilities", U64(0)),
        prop("UMask", Value::U32(0o077)),
        prop("DevicePolicy", s("closed")),
        prop(
            "DeviceAllow",
            Value::Devices(vec![("/dev/net/tun".to_owned(), "rw".to_owned())]),
        ),
        prop("ProtectClock", Bool(true)),
        prop("ProtectHostname", Bool(true)),
        prop("RestrictRealtime", Bool(true)),
        prop("RestrictSUIDSGID", Bool(true)),
        prop("LockPersonality", Bool(true)),
        prop("MemoryDenyWriteExecute", Bool(true)),
        prop(
            "SystemCallFilter",
            Value::Filter {
                allow: true,
                names: vec![
                    "@system-service".to_owned(),
                    "@mount".to_owned(),
                    "setns".to_owned(),
                ],
            },
        ),
        prop(
            "SystemCallArchitectures",
            Value::List(vec!["native".into()]),
        ),
        prop("SystemCallErrorNumber", Value::I32(1)),
        families(&["AF_UNIX", "AF_INET", "AF_INET6", "AF_NETLINK"]),
        prop("IPAddressDeny", Value::Nets(denied_addresses(host))),
        prop("MemoryMax", U64(NETWORK_MEMORY)),
        prop("MemorySwapMax", U64(0)),
        prop("TasksMax", U64(16)),
        prop("KillMode", s("control-group")),
        prop("SendSIGKILL", Bool(true)),
        prop("TimeoutStartUSec", U64(20_000_000)),
        prop("TimeoutStopUSec", U64(5_000_000)),
    ];
    Some(Unit { name, properties })
}

/// How the description of a unit that removes a left namespace starts.
/// The rest is the path of the namespace.
pub const REMOVAL_DESCRIPTION: &str = "True Open Seat removal of the network namespace ";

/// The unit that removes the namespace of `main_unit` after its network
/// unit ended without doing so. It has the network unit's name: there is
/// one name for each namespace, so the two never exist at once.
///
/// Why it is needed: a network unit removes its namespace in commands
/// that run after it stopped, in the unit's own control group. systemd
/// 257 kills that group whole through the kernel's `cgroup.kill` for
/// `systemctl kill --signal=KILL`, and the kernel then kills every
/// process that is later started straight into the group, which is how
/// systemd 257 starts a unit's commands. So those commands die before
/// they run, and the namespace stays (seen on Debian 13 with Linux 6.18;
/// not with systemd 252 or 255). A new unit has a new control group.
///
/// It runs as root in the host's mount namespace, as the network unit's
/// own commands do, with one capability, and nothing of a request is in
/// it.
pub fn network_removal(host: &Host, main_unit: &str) -> Option<Unit> {
    let name = network_unit(&host.prefix, main_unit)?;
    let path = path_text(&namespace_path(host, main_unit)?);
    let command = |program: &str, args: &[&str], ignore: bool| {
        let mut argv = vec![program.to_owned()];
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        let mut flags = vec!["no-env-expand".to_owned()];
        if ignore {
            flags.push("ignore-failure".to_owned());
        }
        Exec {
            path: program.to_owned(),
            argv,
            flags,
        }
    };
    use Value::{Bool, U64};
    let properties = vec![
        prop("Description", s(format!("{REMOVAL_DESCRIPTION}{path}"))),
        prop("Type", s("oneshot")),
        prop(
            "ExecStartEx",
            Value::Exec(vec![
                // Fails when nothing is mounted there any more.
                command("/usr/bin/umount", &["--lazy", &path], true),
                command("/usr/bin/rm", &["-f", &path], false),
            ]),
        ),
        prop("StandardInputFileDescriptor", Value::Fd(Handle::Null)),
        prop("NoNewPrivileges", Bool(true)),
        // CAP_SYS_ADMIN (21), to unmount. The file is root's own.
        prop("CapabilityBoundingSet", U64(1u64 << 21)),
        prop("AmbientCapabilities", U64(0)),
        prop("TasksMax", U64(16)),
        prop("KillMode", s("control-group")),
        prop("SendSIGKILL", Bool(true)),
        prop("TimeoutStartUSec", U64(10_000_000)),
    ];
    Some(Unit { name, properties })
}

/// How long the step of a volume may take before systemd ends it.
pub const VOLUME_STEP_TIME: Duration = Duration::from_secs(10);

/// The unit that does the one step of a volume the helper's own unit may
/// not (DL-16): `openseat-helper volume-step <json>`, which sets the owner
/// and the mode of the volume's directory, its project id and the limit.
/// `volumes_dir` is all it can write to, and it has no network.
///
/// There is no `RestrictSUIDSGID`, which would refuse mode 2770. The
/// capabilities are CAP_CHOWN (0), CAP_DAC_OVERRIDE (1), CAP_FOWNER (3),
/// CAP_FSETID (4) and, for the quota, CAP_SYS_ADMIN (21). The directory of
/// the helper stays visible, so there is no `ProtectHome` that could hide a
/// `volumes_dir`.
///
/// It stays known after its end, so that the helper can read how it ended.
pub fn volume_step(host: &Host, volumes_dir: &Path, id: VolumeId, json: String) -> Unit {
    use Value::{Bool, U64};
    let launcher = path_text(&host.launcher);
    let properties = vec![
        prop(
            "Description",
            s(format!("True Open Seat step of volume {id}")),
        ),
        prop("Type", s("oneshot")),
        prop("RemainAfterExit", Bool(true)),
        prop(
            "ExecStartEx",
            Value::Exec(vec![Exec {
                path: launcher.clone(),
                argv: vec![launcher, crate::volumes::STEP_COMMAND.to_owned(), json],
                flags: vec!["no-env-expand".to_owned()],
            }]),
        ),
        prop("StandardInputFileDescriptor", Value::Fd(Handle::Null)),
        prop("NoNewPrivileges", Bool(true)),
        prop(
            "CapabilityBoundingSet",
            U64(1 | (1 << 1) | (1 << 3) | (1 << 4) | (1 << 21)),
        ),
        prop("AmbientCapabilities", U64(0)),
        prop("UMask", Value::U32(0o077)),
        prop("ProtectSystem", s("strict")),
        prop("ReadWritePaths", Value::List(vec![path_text(volumes_dir)])),
        prop("PrivateNetwork", Bool(true)),
        families(&["AF_UNIX"]),
        prop("PrivateIPC", Bool(true)),
        prop("DevicePolicy", s("closed")),
        prop("ProtectKernelTunables", Bool(true)),
        prop("ProtectKernelModules", Bool(true)),
        prop("ProtectKernelLogs", Bool(true)),
        prop("ProtectControlGroups", Bool(true)),
        prop("ProtectClock", Bool(true)),
        prop("ProtectHostname", Bool(true)),
        prop("RestrictNamespaces", U64(0)),
        prop("RestrictRealtime", Bool(true)),
        prop("LockPersonality", Bool(true)),
        prop("MemoryDenyWriteExecute", Bool(true)),
        prop(
            "SystemCallFilter",
            Value::Filter {
                allow: true,
                names: vec!["@system-service".to_owned(), "quotactl".to_owned()],
            },
        ),
        prop(
            "SystemCallArchitectures",
            Value::List(vec!["native".into()]),
        ),
        prop("SystemCallErrorNumber", Value::I32(1)),
        prop("MemoryMax", U64(NETWORK_MEMORY)),
        prop("MemorySwapMax", U64(0)),
        prop("TasksMax", U64(16)),
        prop("KillMode", s("control-group")),
        prop("SendSIGKILL", Bool(true)),
        prop("TimeoutStartUSec", U64(micros(VOLUME_STEP_TIME))),
        prop("TimeoutStopUSec", U64(5_000_000)),
    ];
    Unit {
        name: format!("{}{id}.service", host.prefix.kind_start('v')),
        properties,
    }
}

/// The unit whose namespace an entry of `Host::netns_dir` is: for the
/// file name `i-<instance>`, `P-i-<instance>.service`. `None` for
/// every other name, such as the resolver file's.
pub fn main_unit_of_namespace(prefix: &Prefix, file_name: &str) -> Option<String> {
    let main = format!("{}-{file_name}.service", prefix.name());
    network_stem(prefix, &main).is_some().then_some(main)
}

/// The variables a build takes from the helper's environment. The same
/// three the Hub passes to builds on the `process` backend.
pub const BUILD_ENV_FROM_HELPER: [&str; 3] = ["SSL_CERT_FILE", "UV_NATIVE_TLS", "UV_SYSTEM_CERTS"];

/// Picks the build variables out of an environment. `SSL_CERT_FILE` is
/// kept only when it is a plain absolute path, because the file is made
/// visible inside every build unit.
pub fn build_variables(
    environment: impl Iterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = environment
        .filter(|(name, value)| {
            BUILD_ENV_FROM_HELPER.contains(&name.as_str())
                && !value.is_empty()
                && !value.contains('\0')
                && (name != "SSL_CERT_FILE" || plain_absolute(Path::new(value)))
        })
        .collect();
    found.sort();
    found
}

/// Whether a path is absolute and has no `.` or `..` part. Judged on the
/// text, because the path is later given to systemd as text.
fn plain_absolute(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    text.starts_with('/')
        && text
            .split('/')
            .skip(1)
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Where distributions keep the list of certificate authorities, and where
/// the links in `/etc/ssl` lead: `/etc/pki` on RHEL and Fedora,
/// `/etc/ca-certificates` on Arch, `/var/lib/ca-certificates` on SUSE. A
/// program with an OpenSSL of its own, such as Cargo, looks in all of them.
/// Of `/etc/pki` only the authorities: beside them lie private keys and the
/// host's subscription.
const CERTIFICATE_PATHS: [&str; 6] = [
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/pki/ca-trust/extracted",
    "/etc/pki/tls/certs",
    "/etc/pki/tls/cert.pem",
    "/var/lib/ca-certificates",
];

/// System paths every unit sees, read-only, beside `CERTIFICATE_PATHS`.
/// Everything else of the host is absent.
const SYSTEM_PATHS: [&str; 13] = [
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/alternatives",
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/localtime",
    "/etc/R",
];

/// The directory an interpreter is installed in, when it is not beneath
/// `/usr`: for `/opt/python/3.13.1/bin/python3`, `/opt/python/3.13.1`.
pub fn interpreter_root(interpreter: &Path) -> Option<PathBuf> {
    if interpreter.starts_with("/usr") {
        return None;
    }
    let bin = interpreter.parent()?;
    let root = if bin.file_name().is_some_and(|n| n == "bin") {
        bin.parent()?
    } else {
        bin
    };
    // Never the root directory or one of its direct children, such as
    // `/opt`: that would show a unit far more than one interpreter.
    (root.components().count() > 2).then(|| root.to_path_buf())
}

/// `resolv_conf`: a file to show as `/etc/resolv.conf` in place of the
/// host's.
fn read_only_binds(extra: &[&Path], resolv_conf: Option<&Path>) -> Vec<Bind> {
    let mut binds = vec![Bind::same(Path::new("/usr"))];
    binds.extend(SYSTEM_PATHS.iter().map(|p| match resolv_conf {
        Some(file) if *p == "/etc/resolv.conf" => Bind {
            source: path_text(file),
            destination: (*p).to_owned(),
            optional: false,
        },
        _ => Bind::optional(p),
    }));
    binds.extend(CERTIFICATE_PATHS.iter().map(|p| Bind::optional(p)));
    for path in extra {
        if !path.starts_with("/usr") && !binds.iter().any(|b| Path::new(&b.source) == *path) {
            binds.push(Bind::same(path));
        }
    }
    binds
}

pub(crate) const LOOPBACK_V4: Net = Net::new(IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 0)), 8);
const LINK_LOCAL_V4: Net = Net::new(IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 0, 0)), 16);
const LINK_LOCAL_V6: Net = Net::new(
    IpAddr::V6(std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0)),
    10,
);
pub(crate) const ANY_V4: Net = Net::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);
pub(crate) const ANY_V6: Net = Net::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0);

/// The smallest and largest size of a unit's temporary directories.
const TMP_MIN: u64 = 16 * 1024 * 1024;
const TMP_MAX: u64 = 1024 * 1024 * 1024;

/// The size of each of a unit's three memory-backed directories, `/tmp`,
/// `/var/tmp` and `/dev/shm`: a sixth of its memory limit, within fixed
/// bounds. What is written there counts against the memory limit. At half
/// the limit each, a unit that filled two of them was killed for lack of
/// memory on the first host that enforced the limit; at a sixth each,
/// filling all three leaves half the limit to the application.
pub fn tmp_size(memory_bytes: u64) -> u64 {
    (memory_bytes / 6).clamp(TMP_MIN, TMP_MAX)
}

/// The filesystems made for every unit: an empty read-only root, and
/// private, size-limited temporary directories.
///
/// Found by experiment (E2, E11): `PrivateTmp` puts `/tmp` on the host's
/// disk without a size limit, and `PrivateDevices` leaves `/dev/shm` the
/// host's own, shared by every unit. Both are replaced here, and
/// `/dev/hugepages` is covered by an empty directory.
fn filesystems(tmp_bytes: u64) -> Vec<(String, String)> {
    let tmp = format!("rw,nosuid,nodev,size={tmp_bytes},mode=1777");
    let shm = format!("rw,nosuid,nodev,noexec,size={tmp_bytes},mode=1777");
    vec![
        ("/".to_owned(), "ro".to_owned()),
        ("/tmp".to_owned(), tmp.clone()),
        ("/var/tmp".to_owned(), tmp),
        ("/dev/shm".to_owned(), shm),
        ("/dev/hugepages".to_owned(), "ro,size=0".to_owned()),
    ]
}

/// The properties every unit has, whatever it runs.
fn sandbox(
    user: Owner,
    read_only: Vec<Bind>,
    writable: Vec<Bind>,
    tmp_bytes: u64,
) -> Vec<Property> {
    use Value::{Bool, U32, U64};
    vec![
        // Identity. Numeric, chosen by the helper. systemd needs an
        // account for the id; see `users`.
        prop("User", s(user.uid.to_string())),
        prop("Group", s(user.gid.to_string())),
        prop("NoNewPrivileges", Bool(true)),
        prop("CapabilityBoundingSet", U64(0)),
        prop("AmbientCapabilities", U64(0)),
        prop("RestrictSUIDSGID", Bool(true)),
        // Not 022: the Hub must be able to open the instance's socket, and
        // `bind` applies the umask (see `files::share_socket_dir`). The
        // group is the space's own, so this opens nothing to anyone else.
        prop("UMask", U32(0o007)),
        // Filesystem: an empty root, then only what is listed.
        prop("TemporaryFileSystem", Value::TmpFs(filesystems(tmp_bytes))),
        prop("BindReadOnlyPaths", Value::Binds(read_only)),
        prop("BindPaths", Value::Binds(writable)),
        prop("MountAPIVFS", Bool(true)),
        // The control-group tree names every other unit, and with it every
        // other instance. A temporary filesystem over it is not applied
        // by systemd 255 (tried); making it inaccessible is.
        prop(
            "InaccessiblePaths",
            Value::List(vec!["/sys/fs/cgroup".to_owned()]),
        ),
        // systemd would otherwise bind the unit's own pressure file there.
        prop("MemoryPressureWatch", s("off")),
        prop("PrivateDevices", Bool(true)),
        prop("PrivateIPC", Bool(true)),
        prop("RemoveIPC", Bool(true)),
        prop("ProtectProc", s("invisible")),
        prop("ProcSubset", s("pid")),
        prop("ProtectKernelTunables", Bool(true)),
        prop("ProtectKernelModules", Bool(true)),
        prop("ProtectKernelLogs", Bool(true)),
        prop("ProtectControlGroups", Bool(true)),
        prop("ProtectClock", Bool(true)),
        prop("ProtectHostname", Bool(true)),
        // No new namespaces: over D-Bus, the set of allowed ones, empty.
        prop("RestrictNamespaces", U64(0)),
        prop("RestrictRealtime", Bool(true)),
        prop("LockPersonality", Bool(true)),
        prop("KeyringMode", s("private")),
        // System calls.
        prop(
            "SystemCallFilter",
            Value::Filter {
                allow: true,
                // `seccomp`, which that set does not have, for the filter
                // the unit's first program adds (`project_filter`). It
                // gives a program nothing: a filter only ever takes calls
                // away, and `prctl`, which the set has, does the same.
                names: vec!["@system-service".to_owned(), "seccomp".to_owned()],
            },
        ),
        // Says that the first program adds that filter. No line of the
        // unit goes to the journal, so nothing else reads this.
        prop("SyslogIdentifier", s(PROJECT_FILTER_MARK)),
        // Without the kernel's keyrings (`@system-service` has them): the
        // keyring of a user id is the kernel's, shared by every process of
        // the id, and outlives a space's units, so content must not reach
        // it (J3). The second assignment takes these names out of the
        // first one's list, as `~@keyring` in a unit file does.
        prop(
            "SystemCallFilter",
            Value::Filter {
                allow: false,
                names: vec!["@keyring".to_owned()],
            },
        ),
        prop(
            "SystemCallArchitectures",
            Value::List(vec!["native".into()]),
        ),
        // EPERM, so that a refused call is an error and not a kill.
        prop("SystemCallErrorNumber", Value::I32(1)),
        // No `SocketBindDeny`: it has no effect on Ubuntu 24.04, whose
        // systemd is built without the BPF framework (E4), and nothing
        // rests on it any more. Every unit has a network namespace of its
        // own, so a port it binds can be reached from inside that
        // namespace only.
        // Output goes to a file, never to a pipe someone must keep open.
        prop("StandardOutputFileDescriptor", Value::Fd(Handle::Log)),
        prop("StandardErrorFileDescriptor", Value::Fd(Handle::Log)),
        // Ending: the whole control group, by force after a short wait.
        prop("KillMode", s("control-group")),
        prop("SendSIGKILL", Bool(true)),
        prop("TimeoutStopUSec", U64(UNIT_STOP_TIME_USEC)),
        prop("OOMPolicy", s("kill")),
        // The unit stays known after its program ended, so that the exit
        // code and an out-of-memory kill can be read. `stop` releases it.
        prop("RemainAfterExit", Bool(true)),
    ]
}

fn limits(cpu: f64, memory_bytes: u64, pids: Option<u32>) -> Vec<Property> {
    // The share of one CPU, as microseconds of CPU time per second.
    let quota = (cpu * 1_000_000.0).round().max(1000.0) as u64;
    let mut out = vec![
        prop("CPUQuotaPerSecUSec", Value::U64(quota)),
        prop("MemoryMax", Value::U64(memory_bytes)),
        prop("MemorySwapMax", Value::U64(0)),
    ];
    if let Some(pids) = pids {
        out.push(prop("TasksMax", Value::U64(u64::from(pids))));
    }
    out
}

pub(crate) fn families(names: &[&str]) -> Property {
    prop(
        "RestrictAddressFamilies",
        Value::Filter {
            allow: true,
            names: names.iter().map(|n| (*n).to_owned()).collect(),
        },
    )
}

/// The values of an instance's unit. All of them were checked by the
/// caller; nothing here is taken from a request unchecked.
#[derive(Clone, Debug)]
pub struct InstanceParams<'a> {
    pub instance_id: &'a InstanceId,
    pub user: Owner,
    pub bundle: Checked<'a>,
    pub environment: Checked<'a>,
    /// `None` for an environment with no interpreter (a Rust program).
    pub interpreter: Option<&'a Path>,
    pub data: Checked<'a>,
    pub run_dir: Checked<'a>,
    /// The unit's Hub socket directory, bound read-only.
    pub hub_socket: Option<Checked<'a>>,
    pub workdir: &'a Path,
    pub command: &'a [String],
    pub limits: &'a Limits,
    pub network: Network,
    pub volumes: &'a [UnitVolume<'a>],
}

/// The unit of an instance.
pub fn instance(host: &Host, p: &InstanceParams<'_>) -> Unit {
    let root = p.interpreter.and_then(interpreter_root);
    let mut extra: Vec<&Path> = vec![&host.launcher];
    if let Some(root) = &root {
        extra.push(root);
    }
    extra.extend([p.bundle.path, p.environment.path]);
    if let Some(hub) = &p.hub_socket {
        extra.push(hub.path);
    }
    let mut writable = vec![Bind::same(p.data.path), Bind::same(p.run_dir.path)];

    let name = host.prefix.instance_unit(p.instance_id);
    let resolv_conf = (p.network == Network::Allow).then(|| host.resolv_conf());
    let mut read_only = read_only_binds(&extra, resolv_conf.as_deref());
    let groups = mount_volumes(p.volumes, &mut read_only, &mut writable);

    let mut launch = vec!["launch".to_owned(), "--".to_owned()];
    launch.extend(p.command.iter().cloned());
    // Every directory of the unit that lies beneath one the Hub's user
    // can write to.
    let mut checked = vec![p.bundle, p.environment, p.data, p.run_dir];
    checked.extend(p.hub_socket);
    checked.extend(p.volumes.iter().map(UnitVolume::checked));
    let argv = checked_program(host, &checked, launch);

    let mut properties = vec![
        prop(
            "Description",
            s(format!("True Open Seat instance {}", p.instance_id)),
        ),
        prop("Type", s("exec")),
        prop(
            "ExecStartEx",
            Value::Exec(vec![Exec {
                path: path_text(&host.launcher),
                argv,
                // The arguments are the publisher's: systemd must not
                // replace `$NAME` in them.
                flags: vec!["no-env-expand".to_owned()],
            }]),
        ),
        prop("WorkingDirectory", s(path_text(p.workdir))),
        // The environment, secrets included, arrives on standard input and
        // is in no property.
        prop(
            "StandardInputFileDescriptor",
            Value::Fd(Handle::Environment),
        ),
    ];
    properties.extend(sandbox(
        p.user,
        read_only,
        writable,
        tmp_size(p.limits.memory.as_bytes()),
    ));
    properties.extend(groups);
    properties.extend(limits(
        p.limits.cpu,
        p.limits.memory.as_bytes(),
        Some(p.limits.pids),
    ));
    properties.extend(instance_network(host, p.network, &name));
    Unit { name, properties }
}

/// The values of a run's unit. All of them were checked by the caller.
#[derive(Clone, Debug)]
pub struct RunParams<'a> {
    pub instance_id: &'a InstanceId,
    pub user: Owner,
    pub bundle: Checked<'a>,
    pub environment: Option<Checked<'a>>,
    pub interpreter: Option<&'a Path>,
    pub data: Checked<'a>,
    /// The writable copy of the bundle, if the run has one.
    pub work: Option<Checked<'a>>,
    /// The output directory, if the run has one.
    pub output: Option<Checked<'a>>,
    /// The directories of configured tools.
    pub tools: &'a [PathBuf],
    /// Where the unit leaves its result. Owned by root.
    pub result_dir: &'a Path,
    /// The unit's Hub socket directory, bound read-only.
    pub hub_socket: Option<Checked<'a>>,
    pub workdir: &'a Path,
    pub command: &'a [String],
    pub limits: &'a Limits,
    pub network: Network,
    pub loopback: bool,
    pub timeout: std::time::Duration,
    pub volumes: &'a [UnitVolume<'a>],
}

/// The stop time of a run's unit, in microseconds
/// ([`openseat_types::helper_protocol::RUN_STOP_TIME`]). systemd uses it
/// once for each stage of a stop, the `ExecStopPost` step that writes the
/// run's result among them ([`openseat_types::helper_protocol::stop_wait`]
/// lists them). With the two seconds of an instance a slow host could end
/// that step before it wrote the result.
pub const RUN_STOP_TIME_USEC: u64 = micros(RUN_STOP_TIME);

/// The stop time of every other unit, in microseconds.
const UNIT_STOP_TIME_USEC: u64 = micros(UNIT_STOP_TIME);

const fn micros(time: Duration) -> u64 {
    time.as_secs() * 1_000_000 + time.subsec_micros() as u64
}

/// The unit of a run: the sandbox of an instance, with what experiment
/// E13 of stage 2a found a run needs.
///
/// *   `RemainAfterExit=no`: a unit that has ended is gone, and a result
///     file says how it ended. `ExecStopPost`, as root, writes that file
///     into a directory the run's own user cannot write to. systemd runs
///     it however the unit ended: exit, signal, time limit, out of memory.
/// *   `RuntimeMaxUSec`: the time limit holds while neither the Hub nor
///     the helper is running.
/// *   `TimeoutStopUSec`: ten seconds, not the two of an instance (see
///     [`RUN_STOP_TIME_USEC`]).
pub fn run(host: &Host, p: &RunParams<'_>) -> Unit {
    let mut roots: Vec<PathBuf> = p
        .interpreter
        .and_then(interpreter_root)
        .into_iter()
        .collect();
    for tool in p.tools {
        if let Some(root) = openseat_types::config::tool_root(tool) {
            // As for an interpreter: never the root directory or one of
            // its direct children.
            if root.components().count() > 2 && !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    let mut extra: Vec<&Path> = vec![&host.launcher];
    extra.extend(roots.iter().map(PathBuf::as_path));
    extra.push(p.bundle.path);
    if let Some(environment) = &p.environment {
        extra.push(environment.path);
    }
    if let Some(hub) = &p.hub_socket {
        extra.push(hub.path);
    }
    // The result directory is bound although the run's user cannot write
    // into it (root owns it, mode 0700): systemd starts the program that
    // writes the result inside the unit's view of the filesystem, and
    // without the bind that program finds no such directory. Tried on
    // systemd: without it every run ends as "failed before it left a
    // result".
    let mut writable = vec![Bind::same(p.data.path), Bind::same(p.result_dir)];
    let mut checked = vec![p.bundle];
    checked.extend(p.environment);
    checked.push(p.data);
    for dir in [p.work, p.output].into_iter().flatten() {
        writable.push(Bind::same(dir.path));
        checked.push(dir);
    }
    checked.extend(p.hub_socket);
    checked.extend(p.volumes.iter().map(UnitVolume::checked));

    let name = host.prefix.run_unit(p.instance_id);
    let resolv_conf = (p.network == Network::Allow).then(|| host.resolv_conf());
    let mut read_only = read_only_binds(&extra, resolv_conf.as_deref());
    let groups = mount_volumes(p.volumes, &mut read_only, &mut writable);
    let mut launch = vec!["launch".to_owned(), "--".to_owned()];
    launch.extend(p.command.iter().cloned());
    let argv = checked_program(host, &checked, launch);
    let launcher = path_text(&host.launcher);

    let mut properties = vec![
        prop(
            "Description",
            s(format!("True Open Seat run {}", p.instance_id)),
        ),
        prop("Type", s("exec")),
        prop(
            "ExecStartEx",
            Value::Exec(vec![Exec {
                path: launcher.clone(),
                argv,
                flags: vec!["no-env-expand".to_owned()],
            }]),
        ),
        prop(
            "ExecStopPostEx",
            Value::Exec(vec![Exec {
                path: launcher.clone(),
                argv: vec![
                    launcher,
                    crate::run::ENDED_COMMAND.to_owned(),
                    path_text(p.result_dir),
                ],
                // As root, outside the limits of the run's user; the
                // result directory is root's.
                flags: vec!["privileged".to_owned(), "no-env-expand".to_owned()],
            }]),
        ),
        prop(
            "RuntimeMaxUSec",
            Value::U64(u64::try_from(p.timeout.as_micros()).unwrap_or(u64::MAX)),
        ),
        prop("WorkingDirectory", s(path_text(p.workdir))),
        prop(
            "StandardInputFileDescriptor",
            Value::Fd(Handle::Environment),
        ),
    ];
    properties.extend(
        sandbox(
            p.user,
            read_only,
            writable,
            tmp_size(p.limits.memory.as_bytes()),
        )
        .into_iter()
        .filter(|property| !["RemainAfterExit", "TimeoutStopUSec"].contains(&property.name)),
    );
    properties.push(prop("RemainAfterExit", Value::Bool(false)));
    properties.push(prop("TimeoutStopUSec", Value::U64(RUN_STOP_TIME_USEC)));
    properties.extend(groups);
    properties.extend(limits(
        p.limits.cpu,
        p.limits.memory.as_bytes(),
        Some(p.limits.pids),
    ));
    if p.network == Network::Deny && p.loopback {
        // A loopback interface of the run's own, in an otherwise empty
        // network namespace (E14): Quarto talks to its Python kernel over
        // TCP on 127.0.0.1. Nothing outside the unit can reach it.
        properties.extend([
            prop("PrivateNetwork", Value::Bool(true)),
            families(&["AF_UNIX", "AF_INET", "AF_INET6", "AF_NETLINK"]),
            prop("IPAddressDeny", Value::Nets(vec![ANY_V4, ANY_V6])),
            prop("IPAddressAllow", Value::Nets(vec![LOOPBACK_V4])),
        ]);
    } else {
        let mut network = instance_network(host, p.network, &name);
        if p.loopback {
            // The same kernel with outbound network: Jupyter and ZeroMQ
            // list the interfaces (`getifaddrs`, over netlink) before they
            // bind to 127.0.0.1, and ZeroMQ aborts when that fails. Without
            // netlink every Quarto document with Python in a space with
            // `network = "allow"` failed to render ("Address family not
            // supported by protocol"). Netlink in the namespace of the
            // unit's own sees that namespace only.
            for property in &mut network {
                if let Value::Filter { names, .. } = &mut property.value
                    && property.name == "RestrictAddressFamilies"
                    && names.iter().any(|n| n == "AF_INET")
                {
                    names.push("AF_NETLINK".to_owned());
                }
            }
        }
        properties.extend(network);
    }
    Unit { name, properties }
}

/// The network properties of an instance. `unit` is the instance's own
/// unit name.
///
/// Either way the unit has a network namespace of its own. So a TCP port
/// it binds can be reached from inside that namespace only, and it shares
/// abstract Unix sockets with no other unit and not with the host
/// (experiment E4 found both open while `allow` meant the host's
/// namespace).
///
/// *   `deny`: an empty namespace, and no address family but Unix sockets.
/// *   `allow`: the namespace the unit's network unit made (see
///     `network`), which `pasta` connects to the outside, outbound only.
///     The instance stops when its network unit does. On top of that the
///     address rules deny link-local addresses and the host's own; the
///     loopback address is the namespace's own and is allowed.
fn instance_network(host: &Host, network: Network, unit: &str) -> Vec<Property> {
    match network {
        Network::Deny => vec![
            prop("PrivateNetwork", Value::Bool(true)),
            families(&["AF_UNIX"]),
        ],
        Network::Allow => {
            // Callers start units of the helper's own naming only; a name
            // without a network unit gets an empty namespace, never the
            // host's.
            let (Some(path), Some(network_unit)) =
                (namespace_path(host, unit), network_unit(&host.prefix, unit))
            else {
                return vec![
                    prop("PrivateNetwork", Value::Bool(true)),
                    families(&["AF_UNIX"]),
                ];
            };
            vec![
                prop("NetworkNamespacePath", s(path_text(&path))),
                prop("BindsTo", Value::List(vec![network_unit.clone()])),
                prop("After", Value::List(vec![network_unit])),
                families(&["AF_UNIX", "AF_INET", "AF_INET6"]),
                prop(
                    "IPAddressAllow",
                    Value::Nets(vec![Net::host(IpAddr::V4(DNS_FORWARD))]),
                ),
                prop("IPAddressDeny", Value::Nets(denied_addresses(host))),
            ]
        }
    }
}

/// The network properties of a build: an empty network namespace of its
/// own. The only way out is the Unix socket of the build's proxy, which
/// the relay inside the unit connects to (see `build`). The address rules
/// say the same once more: nothing but the namespace's own loopback.
fn build_network() -> Vec<Property> {
    vec![
        prop("PrivateNetwork", Value::Bool(true)),
        families(&["AF_UNIX", "AF_INET", "AF_INET6"]),
        prop("IPAddressDeny", Value::Nets(vec![ANY_V4, ANY_V6])),
        prop("IPAddressAllow", Value::Nets(vec![LOOPBACK_V4])),
    ]
}

/// The network of a Rust build's second phase: none at all, not even the
/// loopback the relay of the first phase uses. An Elixir build's has one:
/// `unit_elixir::compile_network`.
fn compile_network() -> Vec<Property> {
    vec![
        prop("PrivateNetwork", Value::Bool(true)),
        families(&["AF_UNIX"]),
        prop("IPAddressDeny", Value::Nets(vec![ANY_V4, ANY_V6])),
    ]
}

/// The values of a build's unit. Limits and tools come from the helper's
/// configuration, not from the request.
#[derive(Clone, Debug)]
pub struct BuildParams<'a> {
    pub build_id: BuildId,
    pub user: Owner,
    /// The scratch directory, with `project`, `cache`, `home` and `tmp`.
    pub build_dir: Checked<'a>,
    /// The environment directory being built.
    pub environment: Checked<'a>,
    pub interpreter: &'a Path,
    pub procedure: Procedure,
    /// The port the relay listens on inside the unit, on its loopback
    /// address; `HTTPS_PROXY` points there.
    pub proxy_port: u16,
    /// The Unix socket of the build's proxy, in a directory of its own
    /// that the unit sees read-only.
    /// Absent only for the compile step of a Rust or Elixir build, which
    /// has no network and no proxy.
    pub proxy_socket: Option<&'a Path>,
    /// That directory; absent when the socket is.
    pub proxy_dir: Option<Checked<'a>>,
    pub cpu: f64,
    pub memory_bytes: u64,
    pub timeout: Duration,
    pub uv: &'a Path,
    pub r_repository: Option<&'a str>,
    /// `repositories.r_platform`; empty when not set.
    pub r_platform: &'a str,
    pub renv_version: &'a str,
    /// The extra commands of the content type's plan, checked by
    /// `check_build_steps`. They run after the procedure's own.
    pub steps: &'a [openseat_types::plan::PlanStep],
    /// The bundle the steps may read; the unit sees it read-only.
    /// Present exactly when there are steps.
    pub bundle: Option<Checked<'a>>,
    /// Set for a resolution (`start_resolve`): the Python version the
    /// package file `project/requirements.txt` is resolved for. The unit
    /// then writes `pylock.toml` into `environment`, which is no
    /// environment but the resolution's output directory; `procedure` is
    /// `python_pylock` and there are no steps.
    pub resolve: Option<&'a str>,
    /// Set exactly for the procedure `rust_cargo`.
    pub rust: Option<RustUnit<'a>>,
    /// Set exactly for the procedure `elixir_mix`.
    pub elixir: Option<ElixirUnit<'a>>,
}

/// What a Rust build unit needs besides the common parts: the checked
/// request, the toolchain's directory, and the limits of `[builds.rust]`.
#[derive(Clone, Debug)]
pub struct RustUnit<'a> {
    pub start: &'a RustStart,
    /// The toolchain's directory, the sysroot, shown read-only.
    pub toolchain: Checked<'a>,
    /// The number of Cargo's jobs.
    pub jobs: u32,
    /// The most the build may write to its scratch directory.
    pub disk_bytes: u64,
    /// The names of the alternative registries the Hub knows: Cargo reads
    /// `CARGO_REGISTRIES_<NAME>_CREDENTIAL_PROVIDER` for each, and the unit
    /// removes it.
    pub registries: &'a [String],
    /// The private registries whose tokens the fetch step is given: each
    /// name and the file of its token. Empty for the compile step.
    pub credentials: &'a [(String, PathBuf)],
    /// The unpacked crates of this build on the host, with
    /// [`RustCache::ScratchAndCrates`] and no other.
    pub crates: Option<Checked<'a>>,
}

/// Where the unit of a Rust build with a cache sees its directories: at
/// places that are the same for every build, so that Cargo finds what an
/// earlier build of the space compiled (D19). The host's own path of the
/// scratch directory is then not shown.
struct Places<'a> {
    /// The parameters with the directories as the unit sees them.
    params: BuildParams<'a>,
    /// The writable bind of the scratch directory.
    scratch: Bind,
    /// The read-only bind of the crates.
    crates: Option<Bind>,
}

impl<'a> Places<'a> {
    fn of(p: &BuildParams<'a>) -> Result<Self, String> {
        let mut params = p.clone();
        let mut crates = None;
        let mut scratch = Bind::same(p.build_dir.path);
        let Some(rust) = params.rust.as_mut() else {
            return Ok(Self {
                params,
                scratch,
                crates,
            });
        };
        if rust.crates.is_some() != (rust.start.cache == Some(RustCache::ScratchAndCrates)) {
            return Err("the unpacked crates are not what the request says".to_owned());
        }
        if rust.start.cache.is_some() {
            scratch.destination = RUST_SCRATCH.to_owned();
            params.build_dir.path = Path::new(RUST_SCRATCH);
        }
        if let Some(dir) = rust.crates.as_mut() {
            crates = Some(Bind {
                destination: RUST_CRATES.to_owned(),
                ..Bind::same(dir.path)
            });
            dir.path = Path::new(RUST_CRATES);
        }
        Ok(Self {
            params,
            scratch,
            crates,
        })
    }
}

/// Whether something the unit sees is in [`RUST_PLACES`] or around it.
fn is_near_places(bind: &Bind) -> bool {
    let (shown, places) = (Path::new(&bind.destination), Path::new(RUST_PLACES));
    shown.starts_with(places) || places.starts_with(shown)
}

/// The directory of `target/` that a profile builds into.
fn target_dir_name(profile: &str) -> &str {
    if profile == "dev" { "debug" } else { profile }
}

/// `watch-disk [<kind>] <bytes> <scratch> <environment> [<crates>] --
/// <command>`: a command that is stopped when the two directories a Rust or Elixir build
/// writes to hold more than the limit together, or when the disk is nearly
/// full.
pub(crate) fn watched(
    p: &BuildParams<'_>,
    kind: Kind,
    disk_bytes: u64,
    command: Vec<String>,
) -> Vec<String> {
    let mut argv = vec!["watch-disk".to_owned()];
    argv.extend(kind.word());
    argv.extend([
        disk_bytes.to_string(),
        path_text(p.build_dir.path),
        path_text(p.environment.path),
    ]);
    // The unpacked crates count too, though the build only reads them.
    argv.extend(
        p.rust
            .as_ref()
            .and_then(|rust| rust.crates)
            .map(|crates| path_text(crates.path)),
    );
    argv.push("--".to_owned());
    argv.extend(command);
    argv
}

/// The variables Cargo reads that could change what a build runs or links,
/// which systemd removes from a Rust unit's environment whatever its manager
/// holds. systemd takes names, not patterns, so the `CARGO_BUILD_*` and
/// `CARGO_TARGET_<triple>_*` ones are listed one by one.
fn rust_unset(host: &str, registries: &[String]) -> Vec<String> {
    let mut names: Vec<String> = [
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTDOCFLAGS",
        "CARGO_ENCODED_RUSTDOCFLAGS",
        "RUSTC_BOOTSTRAP",
        "RUSTDOC",
        "CARGO_REGISTRY_GLOBAL_CREDENTIAL_PROVIDERS",
        "CARGO_REGISTRY_CREDENTIAL_PROVIDER",
        "CARGO_NET_GIT_FETCH_WITH_CLI",
        "CARGO_HTTP_PROXY",
        // Logs of Cargo's network traffic could show the token.
        "CARGO_LOG",
        "CARGO_HTTP_DEBUG",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_BUILD_DEP_INFO_BASEDIR",
        "CARGO_BUILD_INCREMENTAL",
        "CARGO_BUILD_JOBS",
        "CARGO_BUILD_PIPELINING",
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTDOC",
        "CARGO_BUILD_RUSTDOCFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_BUILD_TARGET",
        "CARGO_BUILD_TARGET_DIR",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let triple: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    for suffix in ["LINKER", "RUNNER", "RUSTFLAGS", "RUSTDOCFLAGS"] {
        names.push(format!("CARGO_TARGET_{triple}_{suffix}"));
    }
    for registry in registries {
        let name: String = registry
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        names.push(format!("CARGO_REGISTRIES_{name}_CREDENTIAL_PROVIDER"));
    }
    names
}

/// The commands of a Rust build's phase.
fn rust_commands(
    host: &Host,
    p: &BuildParams<'_>,
    rust: &RustUnit<'_>,
) -> Result<Vec<Exec>, String> {
    let start = rust.start;
    // The listed `cargo`, not a name beneath the toolchain's directory.
    let cargo = path_text(p.interpreter);
    // Cargo reads the manifest named here, and its configuration is
    // looked for from the working directory (`home`), never from the
    // bundle's own `.cargo`.
    let manifest = path_text(&p.build_dir.path.join("project").join("Cargo.toml"));
    let launcher = path_text(&host.launcher);
    let exec = |argv: Vec<String>| Exec {
        path: launcher.clone(),
        argv,
        flags: vec!["no-env-expand".to_owned()],
    };
    // With unpacked crates Cargo reads their configuration, which names their
    // directory as the unit sees it.
    let config: Vec<String> = rust.crates.map_or_else(Vec::new, |crates| {
        let file = crates.path.join(RUST_CRATES_CONFIG);
        vec!["--config".to_owned(), path_text(&file)]
    });
    match start.phase {
        RustPhase::Fetch => {
            // Inside the relay, which needs a program to run: the helper
            // itself.
            let mut argv = vec![launcher.clone()];
            let mut fetch = vec![
                cargo,
                "fetch".to_owned(),
                "--locked".to_owned(),
                "--manifest-path".to_owned(),
                manifest,
            ];
            if config.is_empty() {
                fetch.extend(["--target".to_owned(), start.host.clone()]);
            }
            // Else the fetch is of the whole lockfile: Cargo asks a directory
            // of crates for those of every platform.
            fetch.extend(config);
            argv.extend(watched(p, Kind::Rust, rust.disk_bytes, fetch));
            Ok(vec![exec(argv)])
        }
        RustPhase::Compile => {
            let mut build = vec![
                cargo,
                "build".to_owned(),
                "--frozen".to_owned(),
                "--manifest-path".to_owned(),
                manifest,
                "--profile".to_owned(),
                start.profile.clone(),
            ];
            if let Some(package) = &start.package {
                build.extend(["-p".to_owned(), package.clone()]);
            }
            build.extend(["--bin".to_owned(), start.bin.clone()]);
            let mut features = start.features.clone();
            features.sort();
            features.dedup();
            if !features.is_empty() {
                build.extend(["--features".to_owned(), features.join(",")]);
            }
            if !start.default_features {
                build.push("--no-default-features".to_owned());
            }
            build.extend(["--jobs".to_owned(), rust.jobs.max(1).to_string()]);
            build.extend(config);
            let built = path_text(
                &p.build_dir
                    .path
                    .join("target")
                    .join(target_dir_name(&start.profile))
                    .join(&start.bin),
            );
            let target = path_text(&p.environment.path.join("bin").join(&start.bin));
            // The environment is the build user's until `finish_build`, so
            // the program is put there by this unit. `-D` makes `bin/`.
            let install = vec![
                "/usr/bin/install".to_owned(),
                "-D".to_owned(),
                "-m".to_owned(),
                "0555".to_owned(),
                built,
                target,
            ];
            Ok(vec![
                exec(watched(p, Kind::Rust, rust.disk_bytes, build)),
                exec(watched(p, Kind::Rust, rust.disk_bytes, install)),
            ])
        }
    }
}

/// An R string literal.
fn r_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:04x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The commands of a restore procedure. They are the ones the Hub's
/// `process` backend runs for the same procedure; the helper holds its own
/// copy because the Hub only names the procedure.
fn build_commands(p: &BuildParams<'_>) -> Result<Vec<Exec>, String> {
    let interpreter = path_text(p.interpreter);
    let environment = path_text(p.environment.path);
    let exec = |program: &Path, args: Vec<String>| {
        let path = path_text(program);
        let mut argv = vec![path.clone()];
        argv.extend(args);
        Exec {
            path,
            argv,
            flags: vec!["no-env-expand".to_owned()],
        }
    };
    let words = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    if let Some(python_version) = p.resolve {
        // The same command as `env::resolve_steps` of `openseat-exec`. A
        // package that has only a source archive is built to read its
        // metadata, in this sandbox, as the build that installs it would.
        let out = path_text(&p.environment.path.join("pylock.toml"));
        return Ok(vec![exec(
            p.uv,
            words(&[
                "pip",
                "compile",
                openseat_types::requirements::FILE_NAME,
                "--format",
                "pylock.toml",
                "--python",
                &interpreter,
                "--python-version",
                python_version,
                "--no-header",
                "--quiet",
                "-o",
                &out,
            ]),
        )]);
    }
    match p.procedure {
        Procedure::PythonUvLock | Procedure::PythonPylock => {
            let venv = exec(
                p.uv,
                words(&["venv", "--python", &interpreter, &environment]),
            );
            let sync = if p.procedure == Procedure::PythonPylock {
                words(&[
                    "pip",
                    "sync",
                    "--require-hashes",
                    "--compile-bytecode",
                    "pylock.toml",
                ])
            } else {
                words(&[
                    "sync",
                    "--frozen",
                    "--no-install-project",
                    "--no-editable",
                    "--python",
                    &interpreter,
                    "--compile-bytecode",
                ])
            };
            Ok(vec![venv, exec(p.uv, sync)])
        }
        Procedure::RRenv => {
            let repository = p.r_repository.ok_or_else(|| {
                "`repositories.r` is not set in the configuration, so an R environment \
                 cannot be built"
                    .to_owned()
            })?;
            // `interpreters.r` lists the `R` binary; `Rscript` is beside it.
            let rscript = p.interpreter.with_file_name("Rscript");
            let bootstrap = r_string(&path_text(&p.build_dir.path.join("bootstrap-lib")));
            let library = r_string(&path_text(&p.environment.path.join("library")));
            let repo = r_string(repository.trim_end_matches('/'));
            let wanted = r_string(p.renv_version);
            let agent = "options(HTTPUserAgent = sprintf(\"R/%s R (%s)\", getRversion(), \
                         paste(getRversion(), R.version[[\"platform\"]], R.version[[\"arch\"]], \
                         R.version[[\"os\"]])))";
            // The exact renv version, wherever the repository keeps it: a
            // plain `install.packages("renv")` gives whatever is newest
            // that day. The same text as `env::r_renv` of `openseat-exec`.
            let install = format!(
                "{agent}; repo <- {repo}; wanted <- {wanted}; lib <- {bootstrap}; \
                 name <- paste0(\"renv_\", wanted, \".tar.gz\"); \
                 file <- file.path(tempdir(), name); got <- FALSE; why <- \"\"; \
                 note <- function(c) {{ why <<- conditionMessage(c); FALSE }}; \
                 for (url in paste0(repo, c(\"/src/contrib/\", \"/src/contrib/Archive/renv/\"), name)) {{ \
                 got <- tryCatch(utils::download.file(url, file, quiet = TRUE, mode = \"wb\") == 0, \
                 error = note, warning = note); if (got) break }}; \
                 if (!got) stop(\"renv \", wanted, \" (tools.renv_version) could not be fetched from \", repo, \
                 \" (repositories.r): \", why); \
                 utils::install.packages(file, repos = NULL, type = \"source\", lib = lib); \
                 if (as.character(utils::packageVersion(\"renv\", lib.loc = lib)) != wanted) \
                 stop(\"the repository's renv_\", wanted, \".tar.gz holds another version\")"
            );
            // `renv.tar.exe = ""`: renv unpacks with R's own `untar`, not
            // the host's `tar`. `RestrictSUIDSGID` makes `openat2` fail
            // with ENOSYS (systemd cannot inspect its mode), and a GNU tar
            // that opens every member with `openat2` and does not fall back
            // (Ubuntu 26.04's) then unpacks nothing. Not in `openseat-exec`:
            // a container's filter has no such rule.
            let restore = format!(
                "{agent}; options(renv.tar.exe = \"\"); library(renv, lib.loc = {bootstrap}); \
                 renv::restore(lockfile = \"renv.lock\", library = {library}, prompt = FALSE, clean = TRUE)"
            );
            let step = |code: String| exec(&rscript, vec!["--vanilla".into(), "-e".into(), code]);
            Ok(vec![step(install), step(restore)])
        }
        Procedure::RustCargo => Err("a Rust build is made by `rust_commands`".to_owned()),
        Procedure::ElixirMix => Err("an Elixir build is made by `unit_elixir`".to_owned()),
    }
}

/// The variables that point a build's programs at its relay.
fn proxy_variables(port: u16) -> Vec<String> {
    let proxy = format!("http://127.0.0.1:{port}");
    let mut env = Vec::new();
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
    ] {
        env.push(format!("{name}={proxy}"));
    }
    // Nothing bypasses the proxy.
    env.push("NO_PROXY=".to_owned());
    env.push("no_proxy=".to_owned());
    env
}

/// The whole environment of a build's commands. It holds no secret, so it
/// may be a unit property.
fn build_environment(p: &BuildParams<'_>) -> Vec<String> {
    let dir = |name: &str| path_text(&p.build_dir.path.join(name));
    let mut env = vec![
        format!("HOME={}", dir("home")),
        format!("TMPDIR={}", dir("tmp")),
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
        "LANG=C.UTF-8".to_owned(),
    ];
    env.extend(proxy_variables(p.proxy_port));
    let environment = path_text(p.environment.path);
    if let Some(rust) = &p.rust {
        // A Rust build's environment is its own: nothing of the host's,
        // and no proxy in the second phase.
        let bin = p.interpreter.parent().unwrap_or(rust.toolchain.path);
        let toolchain = path_text(bin);
        let rustc = path_text(&p.interpreter.with_file_name("rustc"));
        let mut env = vec![
            format!("HOME={}", dir("home")),
            format!("TMPDIR={}", dir("tmp")),
            format!("PATH={toolchain}:/usr/bin:/bin"),
            "LANG=C.UTF-8".to_owned(),
            format!("CARGO_HOME={}", dir("cargo-home")),
            format!("CARGO_TARGET_DIR={}", dir("target")),
            format!("RUSTC={rustc}"),
        ];
        if rust.start.phase == RustPhase::Fetch {
            env.extend(proxy_variables(p.proxy_port));
        }
        return env;
    }
    if let Some(elixir) = &p.elixir {
        let mut env = unit_elixir::environment(p, elixir);
        if !elixir.compiles() {
            env.extend(proxy_variables(p.proxy_port));
        }
        return env;
    }
    match p.procedure {
        Procedure::PythonUvLock | Procedure::PythonPylock => {
            env.push(format!("UV_CACHE_DIR={}", dir("cache")));
            env.push("UV_LINK_MODE=copy".to_owned());
            env.push("UV_PYTHON_DOWNLOADS=never".to_owned());
            env.push("UV_NO_CONFIG=1".to_owned());
            env.push("UV_NO_PROGRESS=1".to_owned());
            if p.resolve.is_some() {
                // A resolution installs nothing: no environment to name.
            } else if p.procedure == Procedure::PythonPylock {
                env.push(format!("VIRTUAL_ENV={environment}"));
            } else {
                env.push(format!("UV_PROJECT_ENVIRONMENT={environment}"));
            }
        }
        Procedure::RRenv => {
            env.push(format!("RENV_PATHS_CACHE={}", dir("cache")));
            env.push("RENV_CONFIG_CACHE_SYMLINKS=FALSE".to_owned());
            env.push(format!(
                "RENV_CONFIG_REPOS_OVERRIDE={}",
                p.r_repository.unwrap_or_default()
            ));
            // renv turns the address of a Package Manager repository into
            // the one that serves pre-built packages for this distribution.
            if !p.r_platform.is_empty() {
                env.push(format!("RENV_PPM_PLATFORM={}", p.r_platform));
            }
            // The bundle's renv files must not run.
            env.push("RENV_CONFIG_AUTOLOADER_ENABLED=FALSE".to_owned());
            // Packages installed on the host are not seen, so a package
            // the lockfile leaves out is missing here and not at the
            // first request.
            env.push(format!("R_LIBS_SITE={}", dir("bootstrap-lib")));
            env.push(format!("R_LIBS_USER={}", dir("bootstrap-lib")));
        }
        Procedure::RustCargo | Procedure::ElixirMix => {}
    }
    env
}

/// Wraps a build command in the helper's relay: `openseat-helper relay
/// PORT SOCKET -- COMMAND`. The relay listens on the loopback port inside
/// the unit's own network namespace and carries each connection to the
/// proxy's Unix socket, because uv and R cannot use a proxy on a Unix
/// socket themselves.
fn with_relay(
    host: &Host,
    p: &BuildParams<'_>,
    command: Exec,
    step: Option<(usize, &openseat_types::plan::PlanStep)>,
) -> Result<Exec, String> {
    let launcher = path_text(&host.launcher);
    let (Some(socket), Some(_)) = (p.proxy_socket, p.proxy_dir) else {
        return Err("a build with a network has a proxy".to_owned());
    };
    let mut relay = vec![
        "relay".to_owned(),
        p.proxy_port.to_string(),
        path_text(socket),
    ];
    // One of the plan's own steps: the relay names it in the log and
    // sets its variables beneath the unit's.
    if let Some((number, step)) = step {
        relay.extend([
            "step".to_owned(),
            number.to_string(),
            p.steps.len().to_string(),
        ]);
        relay.extend(
            step.env
                .iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
    }
    relay.push("--".to_owned());
    relay.extend(command.argv);
    // systemd makes the mounts anew for every command of a unit, so every
    // command checks them.
    let mut checked = vec![p.build_dir, p.environment];
    checked.extend(p.proxy_dir);
    checked.extend(p.bundle);
    checked.extend(p.rust.as_ref().map(|rust| rust.toolchain));
    checked.extend(p.rust.as_ref().and_then(|rust| rust.crates));
    let argv = checked_program(host, &checked, relay);
    Ok(Exec {
        path: launcher,
        argv,
        flags: command.flags,
    })
}

/// The unit of an environment build. Fails only when the configuration
/// lacks what the procedure needs.
///
/// A build has no network: its namespace is empty. Every command runs
/// under the helper's relay, which is its only way out and ends at the
/// build's proxy, so the proxy's list of allowed hosts is the whole
/// policy. (Before, a build shared the host's namespace and could connect
/// to every loopback port of the host: experiment E4.)
pub fn build(host: &Host, p: &BuildParams<'_>) -> Result<Unit, String> {
    let Places {
        params,
        scratch,
        crates,
    } = Places::of(p)?;
    let p = &params;
    // The steps are checked here too, whoever calls: a step is a program
    // beneath the environment, the bundle or `/usr`, and nothing else.
    openseat_types::helper_protocol::check_build_steps(
        p.steps,
        p.environment.path,
        p.bundle.map(|bundle| bundle.path),
    )?;
    if let Some(version) = p.resolve {
        if !openseat_types::helper_protocol::is_python_version(version) {
            return Err("the Python version of a resolution is not a version".to_owned());
        }
        if !p.steps.is_empty() || p.bundle.is_some() || p.procedure != Procedure::PythonPylock {
            return Err("a resolution has no steps and no bundle".to_owned());
        }
    }
    if p.elixir.is_some() != (p.procedure == Procedure::ElixirMix) {
        return Err("an Elixir build, and no other, names its toolchain".to_owned());
    }
    if let Some(elixir) = &p.elixir {
        if !p.steps.is_empty() || p.bundle.is_some() || p.resolve.is_some() || p.rust.is_some() {
            return Err("an Elixir build has no steps and no bundle".to_owned());
        }
        let start = elixir.start;
        if elixir.toolchain().map(|dir| dir.path)
            != [&start.elixir_dir, &start.erlang_dir, &start.mix_home].map(PathBuf::as_path)
        {
            return Err("the toolchain is not the one the request names".to_owned());
        }
        check_elixir_start(start, p.interpreter, &[])?;
    }
    // The second phase of a Rust or Elixir build, which has no proxy.
    let compile_only = p
        .rust
        .as_ref()
        .is_some_and(|rust| rust.start.phase == RustPhase::Compile)
        || p.elixir.as_ref().is_some_and(ElixirUnit::compiles);
    let mut commands: Vec<Exec> = match &p.rust {
        Some(rust) => {
            if p.procedure != Procedure::RustCargo
                || !p.steps.is_empty()
                || p.bundle.is_some()
                || p.resolve.is_some()
            {
                return Err("a Rust build has no steps and no bundle".to_owned());
            }
            if rust.toolchain.path != rust.start.toolchain_dir {
                return Err("the toolchain is not the one the request names".to_owned());
            }
            check_rust_start(rust.start, p.interpreter, &[])?;
            let commands = rust_commands(host, p, rust)?;
            if compile_only {
                // No relay and no proxy: the commands run as they are.
                let mut checked = vec![p.build_dir, p.environment, rust.toolchain];
                checked.extend(rust.crates);
                checked.dedup();
                commands
                    .into_iter()
                    .map(|command| Exec {
                        path: path_text(&host.launcher),
                        argv: checked_program(host, &checked, command.argv),
                        flags: command.flags,
                    })
                    .collect()
            } else {
                commands
                    .into_iter()
                    .map(|command| with_relay(host, p, command, None))
                    .collect::<Result<_, _>>()?
            }
        }
        None if p.procedure == Procedure::RustCargo => {
            return Err("a Rust build names its selection".to_owned());
        }
        None => match &p.elixir {
            Some(elixir) if elixir.compiles() => unit_elixir::compile_commands(host, p, elixir),
            Some(elixir) => {
                let fetch = unit_elixir::fetch_command(host, p, elixir);
                vec![with_relay(host, p, fetch, None)?]
            }
            None => build_commands(p)?
                .into_iter()
                .map(|command| with_relay(host, p, command, None))
                .collect::<Result<_, _>>()?,
        },
    };
    for (n, step) in p.steps.iter().enumerate() {
        let command = Exec {
            path: step.command[0].clone(),
            argv: step.command.clone(),
            flags: vec!["no-env-expand".to_owned()],
        };
        commands.push(with_relay(host, p, command, Some((n + 1, step)))?);
    }
    // Elixir's own directory is shown to the compile phase alone.
    let root = match &p.elixir {
        Some(_) => None,
        None => interpreter_root(p.interpreter),
    };
    let mix_program = p.elixir.as_ref().map(|_| unit_elixir::mix_program(host));
    let mut extra: Vec<&Path> = vec![&host.launcher];
    match &mix_program {
        Some(program) => extra.push(program),
        // A Rust build has no use for uv.
        None if p.rust.is_none() => extra.push(p.uv),
        None => {}
    }
    // The bundle, read-only, for the plan's steps alone.
    if let Some(bundle) = &p.bundle {
        extra.push(bundle.path);
    }
    // The directory of the proxy's socket, and nothing else of the
    // runtime directory.
    if let Some(proxy_dir) = &p.proxy_dir
        && !compile_only
    {
        extra.push(proxy_dir.path);
    }
    if let Some(root) = &root {
        extra.push(root);
    }
    // The operator's certificate file must be readable where it is named.
    let certificates = host
        .build_env
        .iter()
        .find(|(name, _)| name == "SSL_CERT_FILE")
        .map(|(_, value)| PathBuf::from(value));
    if let Some(file) = &certificates
        && !CERTIFICATE_PATHS
            .iter()
            .any(|shown| file.starts_with(shown))
    {
        extra.push(file);
    }
    let mut environment = build_environment(p);
    environment.extend(
        host.build_env
            .iter()
            .map(|(name, value)| format!("{name}={value}")),
    );
    // R's own downloads read the certificate file from this name, not
    // from `SSL_CERT_FILE`, which is the one the operator sets.
    if p.procedure == Procedure::RRenv
        && let Some(file) = &certificates
    {
        environment.push(format!("CURL_CA_BUNDLE={}", file.display()));
    }
    let elixir_unset = p.elixir.as_ref().map(|_| unit_elixir::unset(&environment));
    let environment_bind = Bind::same(p.environment.path);
    let mut read_only = read_only_binds(&extra, None);
    // The whole toolchain is the sysroot (RS-44), shown by name even where
    // `/usr` holds it. The three directories of an Elixir toolchain likewise.
    let mut toolchain: Vec<&Path> = Vec::new();
    toolchain.extend(p.rust.as_ref().map(|rust| rust.toolchain.path));
    if let Some(elixir) = p.elixir.as_ref().filter(|elixir| elixir.compiles()) {
        toolchain.extend([elixir.elixir.path, elixir.erlang.path, elixir.mix_home.path]);
    }
    for dir in toolchain {
        if !read_only.iter().any(|b| Path::new(&b.source) == dir) {
            read_only.push(Bind::same(dir));
        }
    }
    if p.rust
        .as_ref()
        .is_some_and(|rust| rust.start.cache.is_some())
        && (is_near_places(&environment_bind) || read_only.iter().any(is_near_places))
    {
        return Err(format!(
            "a directory of the build is in or around `{RUST_PLACES}`, which a Rust build \
             with a cache uses; move it, or turn the cache off with \
             `cache.strategy = none`"
        ));
    }
    let writable = vec![scratch, environment_bind];
    read_only.extend(crates);
    let timeout = u64::try_from(p.timeout.as_micros()).unwrap_or(u64::MAX);
    let mut properties = vec![
        prop(
            "Description",
            s(if p.resolve.is_some() {
                format!("True Open Seat Python resolution {}", p.build_id)
            } else {
                format!("True Open Seat environment build {}", p.build_id)
            }),
        ),
        // One command after the other; the first failure ends the build.
        prop("Type", s("oneshot")),
        prop("ExecStartEx", Value::Exec(commands)),
        prop(
            "WorkingDirectory",
            // A Rust build starts in `home`, so that Cargo looks for its
            // configuration there and not in the bundle's directory. The
            // fetch of an Elixir build reads nothing from where it starts;
            // Mix takes the project it is started in.
            s(path_text(&p.build_dir.path.join(
                if p.rust.is_some() || (p.elixir.is_some() && !compile_only) {
                    "home"
                } else {
                    "project"
                },
            ))),
        ),
        prop("Environment", Value::List(environment)),
        prop("StandardInputFileDescriptor", Value::Fd(Handle::Null)),
        // For a oneshot unit the commands run while it starts.
        prop("TimeoutStartUSec", Value::U64(timeout)),
    ];
    if let Some(rust) = &p.rust {
        properties.push(prop(
            "UnsetEnvironment",
            Value::List(rust_unset(&rust.start.host, rust.registries)),
        ));
        // A token is a credential of the unit, read by systemd as root and
        // shown to the unit's user in its credentials directory: never an
        // environment variable, and not in the compile step.
        if !compile_only && !rust.credentials.is_empty() {
            // No core file, which could hold the token.
            properties.push(prop("LimitCORE", Value::U64(0)));
            properties.push(prop(
                "LoadCredential",
                Value::Credentials(
                    rust.credentials
                        .iter()
                        .map(|(name, file)| (format!("cargo-registry-{name}"), path_text(file)))
                        .collect(),
                ),
            ));
        }
    }
    if let Some(names) = elixir_unset {
        properties.push(prop("UnsetEnvironment", Value::List(names)));
    }
    properties.extend(sandbox(
        p.user,
        read_only,
        writable,
        tmp_size(p.memory_bytes),
    ));
    properties.extend(limits(p.cpu, p.memory_bytes, None));
    properties.extend(match (compile_only, &p.elixir) {
        (true, Some(_)) => unit_elixir::compile_network(),
        (true, None) => compile_network(),
        (false, _) => build_network(),
    });
    Ok(Unit {
        name: host.prefix.build_unit(p.build_id),
        properties,
    })
}

/// Which sandbox a probe unit gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeProfile {
    /// An instance with this network setting.
    Instance(Network),
    /// An environment build.
    Build,
}

/// The values of a probe's unit.
#[derive(Clone, Debug)]
pub struct ProbeParams<'a> {
    /// The unit's name, `openseat-p-<run>-<role>.service`.
    pub name: String,
    pub profile: ProbeProfile,
    pub user: Owner,
    /// Paths the probe may write to, as an instance may write to its data
    /// and runtime directories and a build to its two directories.
    pub writable: &'a [Checked<'a>],
    /// Further paths the probe sees read-only, as an instance sees its
    /// bundle and environment.
    pub read_only: &'a [Checked<'a>],
    /// The arguments of the helper's `probe-inside` command.
    pub arguments: &'a [String],
    pub cpu: f64,
    pub memory_bytes: u64,
    pub pids: Option<u32>,
}

/// The unit of a probe: exactly the sandbox of an instance or of a build,
/// running the helper's own `probe-inside` command, which attempts the
/// forbidden actions and prints what happened. Nothing of a request is in
/// it.
pub fn probe(host: &Host, p: &ProbeParams<'_>) -> Unit {
    let launcher = path_text(&host.launcher);
    let mut inside = vec!["probe-inside".to_owned()];
    inside.extend(p.arguments.iter().cloned());
    let checked: Vec<Checked<'_>> = p.writable.iter().chain(p.read_only).copied().collect();
    let argv = checked_program(host, &checked, inside);
    let mut extra: Vec<&Path> = vec![&host.launcher];
    extra.extend(p.read_only.iter().map(|dir| dir.path));
    let mut properties = vec![
        prop("Description", s("True Open Seat isolation probe")),
        prop("Type", s("exec")),
        prop(
            "ExecStartEx",
            Value::Exec(vec![Exec {
                path: launcher,
                argv,
                flags: vec!["no-env-expand".to_owned()],
            }]),
        ),
        // The tokens of the run arrive on standard input, so that no
        // other user of the host can read them in a unit property.
        prop(
            "StandardInputFileDescriptor",
            Value::Fd(Handle::Environment),
        ),
        // A probe that hangs is ended.
        prop("RuntimeMaxUSec", Value::U64(60_000_000)),
    ];
    let resolv_conf =
        (p.profile == ProbeProfile::Instance(Network::Allow)).then(|| host.resolv_conf());
    properties.extend(sandbox(
        p.user,
        read_only_binds(&extra, resolv_conf.as_deref()),
        p.writable.iter().map(|dir| Bind::same(dir.path)).collect(),
        tmp_size(p.memory_bytes),
    ));
    properties.extend(limits(p.cpu, p.memory_bytes, p.pids));
    properties.extend(match p.profile {
        ProbeProfile::Instance(network) => instance_network(host, network, &p.name),
        ProbeProfile::Build => build_network(),
    });
    Unit {
        name: p.name.clone(),
        properties,
    }
}

/// The open files a unit's `Fd` properties stand for.
#[derive(Clone, Copy, Debug)]
pub struct Handles<'a> {
    pub environment: Option<BorrowedFd<'a>>,
    pub log: BorrowedFd<'a>,
    pub null: BorrowedFd<'a>,
}

/// The mount flag that makes a bind include what is mounted beneath it.
const MS_REC: u64 = 0x4000;

/// A unit's properties as `StartTransientUnit` of
/// `org.freedesktop.systemd1.Manager` takes them: `a(sv)`. Fails when the
/// unit needs a file that was not opened.
pub fn render<'a>(
    unit: &Unit,
    handles: Handles<'a>,
) -> Result<Vec<(&'static str, zvariant::Value<'a>)>, String> {
    use zvariant::Value as V;
    let mut out = Vec::with_capacity(unit.properties.len());
    for property in &unit.properties {
        let value = match &property.value {
            Value::Str(v) => V::from(v.clone()),
            Value::Bool(v) => V::from(*v),
            Value::I32(v) => V::from(*v),
            Value::U32(v) => V::from(*v),
            Value::U64(v) => V::from(*v),
            Value::List(v) => V::from(v.clone()),
            Value::Filter { allow, names } => V::from((*allow, names.clone())),
            Value::Label { ignore, name } => V::from((*ignore, name.clone())),
            Value::Exec(commands) => V::from(
                commands
                    .iter()
                    .map(|c| (c.path.clone(), c.argv.clone(), c.flags.clone()))
                    .collect::<Vec<_>>(),
            ),
            Value::Binds(binds) => V::from(
                binds
                    .iter()
                    .map(|b| (b.source.clone(), b.destination.clone(), b.optional, MS_REC))
                    .collect::<Vec<_>>(),
            ),
            Value::PlainExec(commands) => V::from(
                commands
                    .iter()
                    .map(|c| (c.path.clone(), c.argv.clone(), false))
                    .collect::<Vec<_>>(),
            ),
            Value::TmpFs(pairs) | Value::Devices(pairs) | Value::Credentials(pairs) => {
                V::from(pairs.clone())
            }
            Value::Nets(nets) => V::from(
                nets.iter()
                    .map(|n| match n.address {
                        // AF_INET and AF_INET6.
                        IpAddr::V4(a) => (2i32, a.octets().to_vec(), u32::from(n.prefix)),
                        IpAddr::V6(a) => (10i32, a.octets().to_vec(), u32::from(n.prefix)),
                    })
                    .collect::<Vec<_>>(),
            ),
            Value::Fd(handle) => {
                let fd = match handle {
                    Handle::Environment => handles
                        .environment
                        .ok_or_else(|| format!("`{}` needs the environment file", property.name))?,
                    Handle::Log => handles.log,
                    Handle::Null => handles.null,
                };
                V::from(zvariant::Fd::from(fd))
            }
        };
        out.push((property.name, value));
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use openseat_types::units::ByteSize;
    use std::os::fd::AsFd;

    pub(crate) fn host() -> Host {
        Host {
            launcher: "/usr/lib/openseat/openseat-helper".into(),
            addresses: vec![
                Net::host("127.0.0.1".parse().unwrap()),
                Net::host("192.0.2.10".parse().unwrap()),
            ],
            build_env: Vec::new(),
            netns_dir: "/run/openseat-netns".into(),
            prefix: Prefix::default(),
            pasta: PASTA.into(),
        }
    }

    struct Fixture {
        id: InstanceId,
        limits: Limits,
        command: Vec<String>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                id: "abcdefghijkl".parse().unwrap(),
                limits: Limits {
                    cpu: 1.5,
                    memory: ByteSize::from_gib(2),
                    pids: 64,
                },
                command: vec!["python".into(), "-m".into(), "app".into(), "$HOME".into()],
            }
        }

        fn unit(&self, network: Network, interpreter: &str) -> Unit {
            self.unit_with(network, interpreter, &[])
        }

        fn unit_with(
            &self,
            network: Network,
            interpreter: &str,
            volumes: &[UnitVolume<'_>],
        ) -> Unit {
            instance(
                &host(),
                &InstanceParams {
                    instance_id: &self.id,
                    user: Owner {
                        uid: 61200,
                        gid: 61200,
                    },
                    bundle: dir("/var/lib/openseat/bundles/s/b", 2049, 11),
                    environment: dir("/var/lib/openseat/envs/k", 2049, 12),
                    interpreter: Some(Path::new(interpreter)),
                    data: dir("/var/lib/openseat/spaces/s/data", 2049, 13),
                    run_dir: dir("/run/openseat/i/abcdefghijkl", 25, 14),
                    workdir: Path::new("/var/lib/openseat/bundles/s/b/app"),
                    command: &self.command,
                    limits: &self.limits,
                    network,
                    hub_socket: None,
                    volumes,
                },
            )
        }
    }

    /// A checked directory, with numbers a test can recognise.
    pub(crate) fn dir(path: &'static str, device: u64, inode: u64) -> Checked<'static> {
        Checked {
            path: Path::new(path),
            device,
            inode,
        }
    }

    pub(crate) fn binds(unit: &Unit, name: &str) -> Vec<String> {
        match unit.get(name) {
            Some(Value::Binds(binds)) => binds.iter().map(|b| b.source.clone()).collect(),
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn an_instance_unit_has_exactly_these_properties() {
        let unit = Fixture::new().unit(Network::Deny, "/opt/python/3.13.1/bin/python3");
        assert_eq!(unit.name, "openseat-i-abcdefghijkl.service");
        assert_eq!(
            unit.names(),
            [
                "Description",
                "Type",
                "ExecStartEx",
                "WorkingDirectory",
                "StandardInputFileDescriptor",
                "User",
                "Group",
                "NoNewPrivileges",
                "CapabilityBoundingSet",
                "AmbientCapabilities",
                "RestrictSUIDSGID",
                "UMask",
                "TemporaryFileSystem",
                "BindReadOnlyPaths",
                "BindPaths",
                "MountAPIVFS",
                "InaccessiblePaths",
                "MemoryPressureWatch",
                "PrivateDevices",
                "PrivateIPC",
                "RemoveIPC",
                "ProtectProc",
                "ProcSubset",
                "ProtectKernelTunables",
                "ProtectKernelModules",
                "ProtectKernelLogs",
                "ProtectControlGroups",
                "ProtectClock",
                "ProtectHostname",
                "RestrictNamespaces",
                "RestrictRealtime",
                "LockPersonality",
                "KeyringMode",
                "SystemCallFilter",
                "SyslogIdentifier",
                "SystemCallFilter",
                "SystemCallArchitectures",
                "SystemCallErrorNumber",
                "StandardOutputFileDescriptor",
                "StandardErrorFileDescriptor",
                "KillMode",
                "SendSIGKILL",
                "TimeoutStopUSec",
                "OOMPolicy",
                "RemainAfterExit",
                "CPUQuotaPerSecUSec",
                "MemoryMax",
                "MemorySwapMax",
                "TasksMax",
                "PrivateNetwork",
                "RestrictAddressFamilies",
            ]
        );
        assert_eq!(unit.get("User"), Some(&Value::Str("61200".into())));
        assert_eq!(unit.get("Group"), Some(&Value::Str("61200".into())));
        assert_eq!(unit.get("NoNewPrivileges"), Some(&Value::Bool(true)));
        assert_eq!(unit.get("CapabilityBoundingSet"), Some(&Value::U64(0)));
        // The host's /tmp and /dev/shm are never used: both would be
        // shared or unlimited.
        assert_eq!(unit.get("PrivateTmp"), None);
        let Some(Value::TmpFs(mounts)) = unit.get("TemporaryFileSystem") else {
            panic!()
        };
        let size = (2_u64 << 30) / 6;
        assert_eq!(
            *mounts,
            [
                ("/".to_owned(), "ro".to_owned()),
                (
                    "/tmp".to_owned(),
                    format!("rw,nosuid,nodev,size={size},mode=1777")
                ),
                (
                    "/var/tmp".to_owned(),
                    format!("rw,nosuid,nodev,size={size},mode=1777")
                ),
                (
                    "/dev/shm".to_owned(),
                    format!("rw,nosuid,nodev,noexec,size={size},mode=1777")
                ),
                ("/dev/hugepages".to_owned(), "ro,size=0".to_owned()),
            ]
        );
        assert_eq!(
            unit.get("InaccessiblePaths"),
            Some(&Value::List(vec!["/sys/fs/cgroup".into()]))
        );
        assert_eq!(unit.get("CPUQuotaPerSecUSec"), Some(&Value::U64(1_500_000)));
        assert_eq!(unit.get("MemoryMax"), Some(&Value::U64(2 << 30)));
        assert_eq!(unit.get("MemorySwapMax"), Some(&Value::U64(0)));
        assert_eq!(unit.get("TasksMax"), Some(&Value::U64(64)));
        assert_eq!(
            unit.get("WorkingDirectory"),
            Some(&Value::Str("/var/lib/openseat/bundles/s/b/app".into()))
        );
        assert_eq!(
            filters(&unit),
            [
                &Value::Filter {
                    allow: true,
                    names: vec!["@system-service".into(), "seccomp".into()]
                },
                &Value::Filter {
                    allow: false,
                    names: vec!["@keyring".into()]
                }
            ]
        );
    }

    /// The `SystemCallFilter` assignments of a unit, in order.
    fn filters(unit: &Unit) -> Vec<&Value> {
        unit.properties
            .iter()
            .filter(|p| p.name == "SystemCallFilter")
            .map(|p| &p.value)
            .collect()
    }

    /// Content of every kind (instances, runs, builds and probes) is
    /// denied the kernel's keyrings, with the errno of the other denials
    /// (J3).
    #[test]
    fn no_content_unit_reaches_the_kernel_keyrings() {
        let fixture = Fixture::new();
        let deny = Value::Filter {
            allow: false,
            names: vec!["@keyring".into()],
        };
        let units = [
            fixture.unit(Network::Deny, "/opt/python/3.13.1/bin/python3"),
            run_unit_of(Network::Allow, false),
            build(&host(), &build_params(Procedure::PythonUvLock, None)).unwrap(),
            probe_unit(ProbeProfile::Instance(Network::Deny), None),
            probe_unit(ProbeProfile::Build, None),
        ];
        // What the first program needs for its own filter (GX-29).
        let allow = Value::Filter {
            allow: true,
            names: vec!["@system-service".into(), "seccomp".into()],
        };
        for unit in units {
            assert_eq!(filters(&unit), [&allow, &deny], "{}", unit.name);
            assert_eq!(
                unit.get("SyslogIdentifier"),
                Some(&Value::Str("openseat-project-filter".into())),
                "{}",
                unit.name
            );
            assert_eq!(unit.get("SystemCallErrorNumber"), Some(&Value::I32(1)));
        }
    }

    #[test]
    fn an_instance_sees_only_the_listed_paths_and_writes_only_to_two() {
        let unit = Fixture::new().unit(Network::Deny, "/opt/python/3.13.1/bin/python3");
        let read_only = binds(&unit, "BindReadOnlyPaths");
        assert_eq!(read_only[0], "/usr");
        for path in [
            "/usr/lib/openseat/openseat-helper",
            "/run",
            "/run/dbus",
            "/var",
            "/var/lib/openseat",
            "/etc",
            "/home",
            "/root",
            "/proc",
            "/opt",
        ] {
            assert!(!read_only.iter().any(|p| p == path), "{path} is bound");
        }
        assert!(read_only.contains(&"/opt/python/3.13.1".to_owned()));
        assert!(read_only.contains(&"/var/lib/openseat/bundles/s/b".to_owned()));
        assert!(read_only.contains(&"/var/lib/openseat/envs/k".to_owned()));
        assert_eq!(
            binds(&unit, "BindPaths"),
            [
                "/var/lib/openseat/spaces/s/data",
                "/run/openseat/i/abcdefghijkl"
            ]
        );
        // The required paths are required; only system extras may be absent.
        let Some(Value::Binds(all)) = unit.get("BindReadOnlyPaths") else {
            panic!()
        };
        for bind in all {
            let source = bind.source.as_str();
            let system = SYSTEM_PATHS.contains(&source) || CERTIFICATE_PATHS.contains(&source);
            assert_eq!(bind.optional, system, "{}", bind.source);
            assert_eq!(bind.source, bind.destination);
        }
    }

    #[test]
    fn the_environment_is_in_no_property_and_the_command_is_not_expanded() {
        let unit = Fixture::new().unit(Network::Allow, "/usr/bin/python3.12");
        assert!(!unit.names().contains(&"Environment"));
        assert!(!unit.names().contains(&"EnvironmentFiles"));
        assert!(!unit.names().contains(&"PassEnvironment"));
        assert_eq!(
            unit.get("StandardInputFileDescriptor"),
            Some(&Value::Fd(Handle::Environment))
        );
        assert_eq!(
            unit.get("ExecStartEx"),
            Some(&Value::Exec(vec![Exec {
                path: "/usr/lib/openseat/openseat-helper".into(),
                argv: vec![
                    "/usr/lib/openseat/openseat-helper".into(),
                    // First, the directories the unit must find mounted:
                    // each one that lies beneath a directory of the Hub's.
                    "mounted".into(),
                    "2049:11:/var/lib/openseat/bundles/s/b".into(),
                    "2049:12:/var/lib/openseat/envs/k".into(),
                    "2049:13:/var/lib/openseat/spaces/s/data".into(),
                    "25:14:/run/openseat/i/abcdefghijkl".into(),
                    "--".into(),
                    "launch".into(),
                    "--".into(),
                    "python".into(),
                    "-m".into(),
                    "app".into(),
                    "$HOME".into(),
                ],
                flags: vec!["no-env-expand".into()],
            }]))
        );
    }

    fn nets(unit: &Unit, name: &str) -> Vec<String> {
        match unit.get(name) {
            Some(Value::Nets(nets)) => nets
                .iter()
                .map(|n| format!("{}/{}", n.address, n.prefix))
                .collect(),
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn every_instance_has_a_network_namespace_of_its_own() {
        let fixture = Fixture::new();
        let deny = fixture.unit(Network::Deny, "/usr/bin/python3.12");
        assert_eq!(deny.get("PrivateNetwork"), Some(&Value::Bool(true)));
        assert_eq!(deny.get("NetworkNamespacePath"), None);
        assert_eq!(deny.get("IPAddressDeny"), None);
        assert_eq!(
            deny.get("RestrictAddressFamilies"),
            Some(&Value::Filter {
                allow: true,
                names: vec!["AF_UNIX".into()]
            })
        );
        // The host's resolver file; it is of no use without a network.
        let Some(Value::Binds(binds)) = deny.get("BindReadOnlyPaths") else {
            panic!()
        };
        assert!(
            binds
                .iter()
                .any(|b| b.source == "/etc/resolv.conf" && b.optional)
        );

        let allow = fixture.unit(Network::Allow, "/usr/bin/python3.12");
        // Never the host's namespace: the one its network unit made, and
        // the instance ends when that unit does.
        assert_eq!(allow.get("PrivateNetwork"), None);
        assert_eq!(
            allow.get("NetworkNamespacePath"),
            Some(&Value::Str("/run/openseat-netns/i-abcdefghijkl".into()))
        );
        let network = vec!["openseat-n-i-abcdefghijkl.service".to_owned()];
        assert_eq!(allow.get("BindsTo"), Some(&Value::List(network.clone())));
        assert_eq!(allow.get("After"), Some(&Value::List(network)));
        // Link-local addresses and the host's own are denied; loopback is
        // the namespace's own and is not.
        assert_eq!(
            nets(&allow, "IPAddressDeny"),
            ["169.254.0.0/16", "fe80::/10", "192.0.2.10/32"]
        );
        // The one link-local address that must work: DNS, through pasta.
        assert_eq!(nets(&allow, "IPAddressAllow"), ["169.254.1.1/32"]);
        let Some(Value::Binds(binds)) = allow.get("BindReadOnlyPaths") else {
            panic!()
        };
        let resolv: Vec<&Bind> = binds
            .iter()
            .filter(|b| b.destination == "/etc/resolv.conf")
            .collect();
        assert_eq!(resolv.len(), 1);
        assert_eq!(resolv[0].source, "/run/openseat-netns/resolv.conf");
        assert!(!resolv[0].optional);
        // Binding is not forbidden by a property that has no effect on
        // Ubuntu; it is harmless in a namespace of the unit's own.
        for unit in [&deny, &allow] {
            assert_eq!(unit.get("SocketBindDeny"), None);
        }
    }

    /// The unit of a run of the fixture's instance id, with or without a
    /// network and a loopback interface.
    fn run_unit_of(network: Network, loopback: bool) -> Unit {
        run_unit_with(network, loopback, &[])
    }

    fn run_unit_with(network: Network, loopback: bool, volumes: &[UnitVolume<'_>]) -> Unit {
        let fixture = Fixture::new();
        run(
            &host(),
            &RunParams {
                instance_id: &fixture.id,
                user: Owner {
                    uid: 61200,
                    gid: 61200,
                },
                bundle: dir("/var/lib/openseat/bundles/s/b", 2049, 11),
                environment: Some(dir("/var/lib/openseat/envs/k", 2049, 12)),
                interpreter: Some(Path::new("/opt/python/3.13.1/bin/python3")),
                data: dir("/var/lib/openseat/spaces/s/data", 2049, 13),
                work: None,
                output: None,
                tools: &[],
                result_dir: Path::new("/run/openseat/r/abcdefghijkl/result"),
                hub_socket: None,
                workdir: Path::new("/var/lib/openseat/bundles/s/b/app"),
                command: &fixture.command,
                limits: &fixture.limits,
                network,
                loopback,
                timeout: std::time::Duration::from_secs(60),
                volumes,
            },
        )
    }

    /// Two volumes of a unit: one to write to, one to read.
    fn two_volumes() -> [UnitVolume<'static>; 2] {
        [
            UnitVolume {
                dir: dir("/var/lib/openseat/volumes/systemd/one", 2049, 21),
                target: Path::new("/mnt/shared"),
                read_only: false,
                gid: 70001,
            },
            UnitVolume {
                dir: dir("/var/lib/openseat/volumes/systemd/two", 2050, 22),
                target: Path::new("/mnt/lookup/tables"),
                read_only: true,
                gid: 70002,
            },
        ]
    }

    /// G-1: a unit without volumes is the one of before there were any.
    /// Its properties are pinned by
    /// `an_instance_unit_has_exactly_these_properties`; here, its binds,
    /// its checked directories and that no group is added.
    #[test]
    fn a_unit_without_volumes_is_the_one_of_before() {
        let instance = Fixture::new().unit(Network::Deny, "/usr/bin/python3.12");
        let run = run_unit_of(Network::Deny, false);
        for unit in [&instance, &run] {
            assert!(!unit.names().contains(&"SupplementaryGroups"));
            assert!(!format!("{unit:?}").contains("/mnt"), "{unit:?}");
        }
        let (bundle, env, data) = (
            "2049:11:/var/lib/openseat/bundles/s/b",
            "2049:12:/var/lib/openseat/envs/k",
            "2049:13:/var/lib/openseat/spaces/s/data",
        );
        assert_eq!(
            argv_of(&instance)[1..8],
            [
                "mounted",
                bundle,
                env,
                data,
                "25:14:/run/openseat/i/abcdefghijkl",
                "--",
                "launch"
            ]
        );
        assert_eq!(
            argv_of(&run)[1..7],
            ["mounted", bundle, env, data, "--", "launch"]
        );
        let data = "/var/lib/openseat/spaces/s/data";
        assert_eq!(
            binds(&instance, "BindPaths"),
            [data, "/run/openseat/i/abcdefghijkl"]
        );
        assert_eq!(
            binds(&run, "BindPaths"),
            [data, "/run/openseat/r/abcdefghijkl/result"]
        );
        let shown = binds(&instance, "BindReadOnlyPaths");
        let system = SYSTEM_PATHS.len() + CERTIFICATE_PATHS.len();
        assert_eq!(shown.len(), 1 + system + 2, "{shown:?}");
    }

    fn argv_of(unit: &Unit) -> Vec<String> {
        match unit.get("ExecStartEx") {
            Some(Value::Exec(commands)) => commands[0].argv.clone(),
            other => panic!("{other:?}"),
        }
    }

    /// GX-25: a volume adds its bind, its group and its line in the list of
    /// checked directories, and changes nothing else of a unit.
    #[test]
    fn a_unit_with_volumes() {
        let volumes = two_volumes();
        let interpreter = "/usr/bin/python3.12";
        for (with, without) in [
            (
                Fixture::new().unit_with(Network::Deny, interpreter, &volumes),
                Fixture::new().unit(Network::Deny, interpreter),
            ),
            (
                run_unit_with(Network::Deny, false, &volumes),
                run_unit_of(Network::Deny, false),
            ),
        ] {
            let last = |name: &str| match with.get(name) {
                Some(Value::Binds(binds)) => binds.last().cloned().unwrap(),
                other => panic!("{name}: {other:?}"),
            };
            assert_eq!(
                last("BindPaths"),
                Bind {
                    source: "/var/lib/openseat/volumes/systemd/one".into(),
                    destination: "/mnt/shared".into(),
                    optional: false,
                }
            );
            assert_eq!(
                last("BindReadOnlyPaths"),
                Bind {
                    source: "/var/lib/openseat/volumes/systemd/two".into(),
                    destination: "/mnt/lookup/tables".into(),
                    optional: false,
                }
            );
            assert_eq!(
                with.get("SupplementaryGroups"),
                Some(&Value::List(vec!["70001".into(), "70002".into()]))
            );
            assert_eq!(with.get("UMask"), Some(&Value::U32(0o007)));
            // Without what was added, it is the unit without volumes.
            let mut rest = with.clone();
            rest.properties.retain(|p| p.name != "SupplementaryGroups");
            for property in &mut rest.properties {
                match &mut property.value {
                    Value::Binds(binds) => {
                        binds.pop();
                    }
                    Value::Exec(commands) if property.name == "ExecStartEx" => {
                        let argv = &mut commands[0].argv;
                        let end = argv.iter().position(|a| a == "--").unwrap();
                        let added: Vec<String> = argv.drain(end - 2..end).collect();
                        assert_eq!(added, ["2049:21:/mnt/shared", "2050:22:/mnt/lookup/tables"]);
                    }
                    _ => {}
                }
            }
            assert_eq!(rest, without);
        }
    }

    pub(crate) fn families_of(unit: &Unit) -> Vec<String> {
        match unit.get("RestrictAddressFamilies") {
            Some(Value::Filter { allow: true, names }) => names.clone(),
            other => panic!("RestrictAddressFamilies: {other:?}"),
        }
    }

    /// A run's unit has ten seconds of stop time, set once: for each stage
    /// of a stop, the step that writes its result among them. An instance
    /// keeps its two. The helper's wait for a stop counts with these
    /// times: every stage of a stop at its unit's stop time, and a margin.
    #[test]
    fn a_run_has_ten_seconds_to_stop_and_an_instance_keeps_two() {
        let unit = run_unit_of(Network::Deny, false);
        let stop: Vec<&Value> = unit
            .properties
            .iter()
            .filter(|p| p.name == "TimeoutStopUSec")
            .map(|p| &p.value)
            .collect();
        assert_eq!(stop, [&Value::U64(10_000_000)]);
        let instance = Fixture::new().unit(Network::Deny, "/usr/bin/python3.12");
        assert_eq!(
            instance.get("TimeoutStopUSec"),
            Some(&Value::U64(2_000_000))
        );
        use openseat_types::helper_protocol::{STOP_WAIT_MARGIN, stop_wait};
        let seconds = Duration::from_micros;
        assert_eq!(
            stop_wait(&Prefix::default(), &unit.name),
            seconds(10_000_000) * 5 + STOP_WAIT_MARGIN
        );
        assert_eq!(
            stop_wait(&Prefix::default(), &instance.name),
            seconds(2_000_000) * 4 + STOP_WAIT_MARGIN
        );
    }

    /// A run whose content type asks for a loopback interface (Quarto
    /// with a Jupyter kernel) gets one, and netlink to list it, whatever
    /// its space's network setting. With `allow` it is the namespace of
    /// its network unit, with `deny` an empty one; a run that asks for no
    /// loopback keeps what an instance has.
    #[test]
    fn a_run_with_a_loopback_lists_its_interfaces_with_or_without_a_network() {
        let deny = run_unit_of(Network::Deny, true);
        assert_eq!(deny.name, "openseat-r-abcdefghijkl.service");
        assert_eq!(deny.get("PrivateNetwork"), Some(&Value::Bool(true)));
        assert_eq!(
            families_of(&deny),
            ["AF_UNIX", "AF_INET", "AF_INET6", "AF_NETLINK"]
        );
        assert_eq!(nets(&deny, "IPAddressAllow"), ["127.0.0.0/8"]);

        let allow = run_unit_of(Network::Allow, true);
        assert_eq!(allow.get("PrivateNetwork"), None);
        assert_eq!(
            allow.get("NetworkNamespacePath"),
            Some(&Value::Str("/run/openseat-netns/r-abcdefghijkl".into()))
        );
        assert_eq!(
            families_of(&allow),
            ["AF_UNIX", "AF_INET", "AF_INET6", "AF_NETLINK"]
        );
        // The loopback address is the namespace's own and is not denied.
        assert_eq!(
            nets(&allow, "IPAddressDeny"),
            ["169.254.0.0/16", "fe80::/10", "192.0.2.10/32"]
        );
        assert_eq!(nets(&allow, "IPAddressAllow"), ["169.254.1.1/32"]);

        assert_eq!(
            families_of(&run_unit_of(Network::Allow, false)),
            ["AF_UNIX", "AF_INET", "AF_INET6"]
        );
        assert_eq!(families_of(&run_unit_of(Network::Deny, false)), ["AF_UNIX"]);
    }

    #[test]
    fn a_network_unit_makes_one_namespace_and_forwards_no_port() {
        let unit = network(&host(), "openseat-i-abcdefghijkl.service").unwrap();
        assert_eq!(unit.name, "openseat-n-i-abcdefghijkl.service");
        let path = "/run/openseat-netns/i-abcdefghijkl";
        assert_eq!(
            unit.get("Description"),
            Some(&Value::Str(format!("{NETWORK_DESCRIPTION}{path}")))
        );
        assert_eq!(unit.get("Type"), Some(&Value::Str("forking".into())));
        let commands = |name: &str| match unit.get(name) {
            Some(Value::Exec(commands)) => commands.clone(),
            other => panic!("{name}: {other:?}"),
        };
        let before: Vec<Vec<String>> = commands("ExecStartPreEx")
            .into_iter()
            .map(|c| c.argv)
            .collect();
        assert_eq!(
            before,
            [
                vec![
                    "/usr/bin/umount".to_owned(),
                    "--lazy".to_owned(),
                    path.to_owned()
                ],
                vec!["/usr/bin/touch".to_owned(), path.to_owned()],
                vec![
                    "/usr/bin/unshare".to_owned(),
                    format!("--net={path}"),
                    "/usr/bin/true".to_owned()
                ],
            ]
        );
        let pasta = &commands("ExecStartEx")[0];
        assert_eq!(pasta.path, "/usr/bin/pasta");
        let text = pasta.argv.join(" ");
        assert!(
            text.contains(&format!("--netns {path} ")),
            "the namespace is given by its path: {text}"
        );
        // No port in either direction, and the gateway is not the host.
        for wanted in [
            "-t none",
            "-u none",
            "-T none",
            "-U none",
            "--no-map-gw",
            "--dns-forward 169.254.1.1",
        ] {
            assert!(text.contains(wanted), "`{wanted}` is missing: {text}");
        }
        // pasta itself runs inside the sandbox; only the commands that
        // make and remove the namespace are root's own.
        assert!(!pasta.flags.contains(&"privileged".to_owned()));
        // Under the Hub's own AppArmor profile, where there is one: the
        // host's profile for pasta may not let it open the namespace.
        assert_eq!(
            unit.get("AppArmorProfile"),
            Some(&Value::Label {
                ignore: true,
                name: "openseat-pasta".into()
            })
        );
        let after = commands("ExecStopPostEx");
        assert_eq!(after[0].argv, ["/usr/bin/umount", "--lazy", path]);
        assert_eq!(after[1].argv, ["/usr/bin/rm", "-f", path]);
        for command in commands("ExecStartPreEx").iter().chain(&after) {
            assert!(command.flags.contains(&"privileged".to_owned()));
        }
        assert_eq!(unit.get("NoNewPrivileges"), Some(&Value::Bool(true)));
        assert_eq!(
            unit.get("CapabilityBoundingSet"),
            Some(&Value::U64((1 << 12) | (1 << 21)))
        );
        assert_eq!(
            unit.get("DeviceAllow"),
            Some(&Value::Devices(vec![("/dev/net/tun".into(), "rw".into())]))
        );
        // pasta's own sockets are the instance's way out: the same rules.
        assert_eq!(
            nets(&unit, "IPAddressDeny"),
            ["169.254.0.0/16", "fe80::/10", "192.0.2.10/32"]
        );
        assert_eq!(
            unit.get("User"),
            None,
            "pasta must stay root to enter the namespace"
        );
    }

    #[test]
    fn the_unit_that_removes_a_left_namespace_unmounts_and_removes_that_one_path() {
        let unit = network_removal(&host(), "openseat-i-abcdefghijkl.service").unwrap();
        // The network unit's own name: never both at once.
        assert_eq!(unit.name, "openseat-n-i-abcdefghijkl.service");
        let path = "/run/openseat-netns/i-abcdefghijkl";
        assert_eq!(
            unit.get("Description"),
            Some(&Value::Str(format!("{REMOVAL_DESCRIPTION}{path}")))
        );
        // Not a network unit to a helper that sweeps.
        assert!(!format!("{REMOVAL_DESCRIPTION}{path}").starts_with(NETWORK_DESCRIPTION));
        assert_eq!(unit.get("Type"), Some(&Value::Str("oneshot".into())));
        let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
            panic!()
        };
        let lines: Vec<String> = commands.iter().map(|c| c.argv.join(" ")).collect();
        assert_eq!(
            lines,
            [
                format!("/usr/bin/umount --lazy {path}"),
                format!("/usr/bin/rm -f {path}")
            ]
        );
        // Nothing mounted there is no failure; a file that stays is one.
        assert!(commands[0].flags.contains(&"ignore-failure".to_owned()));
        assert!(!commands[1].flags.contains(&"ignore-failure".to_owned()));
        assert_eq!(unit.get("NoNewPrivileges"), Some(&Value::Bool(true)));
        assert_eq!(
            unit.get("CapabilityBoundingSet"),
            Some(&Value::U64(1 << 21))
        );
        // Only the helper's own names, and only inside its directory.
        for name in [
            "openseat-n-i-x.service",
            "openseat-i-../x.service",
            "other.service",
        ] {
            assert_eq!(network_removal(&host(), name), None, "{name}");
        }
        assert_eq!(
            main_unit_of_namespace(&Prefix::default(), "i-abcdefghijkl").as_deref(),
            Some("openseat-i-abcdefghijkl.service")
        );
        for name in [
            "resolv.conf",
            ".resolv.conf.new",
            "n-i-x",
            "",
            "a/b",
            "..",
            "I-X",
        ] {
            assert_eq!(
                main_unit_of_namespace(&Prefix::default(), name),
                None,
                "{name}"
            );
        }
    }

    /// C156(2) and (3): the network unit, the network namespace and the
    /// stem all come from the prefix; a name of another prefix has none.
    #[test]
    fn the_network_names_come_from_the_prefix_and_no_other_prefix_has_one() {
        let (default, one, two) = (
            Prefix::default(),
            Prefix::new(Some("t")).unwrap(),
            Prefix::new(Some("hostile")).unwrap(),
        );
        let main = |prefix: &Prefix| format!("{}abcdefghijkl.service", prefix.kind_start('i'));
        let host_of = |prefix: &Prefix| Host {
            prefix: prefix.clone(),
            netns_dir: prefix.netns_dir(),
            ..host()
        };
        assert_eq!(
            network_unit(&one, &main(&one)).as_deref(),
            Some("openseat-ns-t-n-i-abcdefghijkl.service")
        );
        assert_eq!(
            main_unit_of(&one, "openseat-ns-t-n-i-abcdefghijkl.service").as_deref(),
            Some("openseat-ns-t-i-abcdefghijkl.service")
        );
        assert_eq!(
            namespace_path(&host_of(&one), &main(&one)),
            Some(PathBuf::from("/run/openseat-ns-t-netns/i-abcdefghijkl"))
        );
        assert_eq!(
            main_unit_of_namespace(&one, "i-abcdefghijkl"),
            Some(main(&one))
        );
        // Without a namespace: today's names.
        assert_eq!(
            namespace_path(&host_of(&default), &main(&default)),
            Some(PathBuf::from("/run/openseat-netns/i-abcdefghijkl"))
        );
        for (mine, theirs) in [
            (&default, &one),
            (&one, &default),
            (&one, &two),
            (&two, &one),
        ] {
            let name = main(theirs);
            assert_eq!(network_unit(mine, &name), None, "{name}");
            assert_eq!(namespace_path(&host_of(mine), &name), None, "{name}");
            let network = network_unit(theirs, &name).unwrap();
            assert_eq!(main_unit_of(mine, &network), None, "{network}");
            // Nor does a stem that is another prefix's make a main unit.
            let stem = name
                .strip_prefix(&format!("{}-", theirs.name()))
                .unwrap()
                .strip_suffix(".service")
                .unwrap();
            assert_ne!(
                main_unit_of_namespace(mine, stem).as_deref(),
                Some(name.as_str())
            );
        }
        assert_eq!(
            main_unit_of_namespace(&default, "ns-t-i-abcdefghijkl"),
            None
        );
        // A namespace's unit is not a default unit with a long stem.
        assert_eq!(network_unit(&default, "openseat-ns-t-i-x.service"), None);
    }

    #[test]
    fn only_the_helpers_own_unit_names_have_a_network_unit() {
        let host = host();
        assert_eq!(
            network_unit(&Prefix::default(), "openseat-p-0123456789ab-first.service").as_deref(),
            Some("openseat-n-p-0123456789ab-first.service")
        );
        assert_eq!(
            main_unit_of(
                &Prefix::default(),
                "openseat-n-p-0123456789ab-first.service"
            )
            .as_deref(),
            Some("openseat-p-0123456789ab-first.service")
        );
        assert_eq!(
            namespace_path(&host, "openseat-i-abcdefghijkl.service"),
            Some(PathBuf::from("/run/openseat-netns/i-abcdefghijkl"))
        );
        for bad in [
            "sshd.service",
            "openseat-.service",
            "openseat-i-abc",
            "openseat-../../etc.service",
            "openseat-i-a/b.service",
            "openseat-i-a b.service",
            "openseat-I-ABC.service",
            "openseat-resolv.conf.service",
            // A network unit has no network unit of its own.
            "openseat-n-i-abcdefghijkl.service",
        ] {
            assert_eq!(network_unit(&Prefix::default(), bad), None, "{bad}");
            assert_eq!(namespace_path(&host, bad), None, "{bad}");
            assert!(network(&host, bad).is_none(), "{bad}");
        }
        for bad in [
            "openseat-i-abcdefghijkl.service",
            "openseat-n-.service",
            "openseat-n-n-x.service",
            "openseat-n-../x.service",
            "dbus.service",
        ] {
            assert_eq!(main_unit_of(&Prefix::default(), bad), None, "{bad}");
        }
    }

    #[test]
    fn instances_get_the_forwarding_resolver_and_the_hosts_search_list() {
        let text = resolv_conf_text(
            "# made by a resolver\nnameserver 127.0.0.53\nnameserver 10.0.0.2\n\
             options edns0 trust-ad\nsearch example.org corp.example\nsortlist 1.2.3.4\n",
        );
        let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            lines,
            [
                "nameserver 169.254.1.1",
                "options edns0 trust-ad",
                "search example.org corp.example",
            ]
        );
        assert_eq!(
            resolv_conf_text("").lines().last(),
            Some("nameserver 169.254.1.1")
        );
    }

    #[test]
    fn an_interpreter_brings_its_own_directory_and_never_a_top_level_one() {
        for (path, root) in [
            ("/opt/python/3.13.1/bin/python3", Some("/opt/python/3.13.1")),
            ("/opt/R/4.4.1/bin/R", Some("/opt/R/4.4.1")),
            ("/usr/bin/python3.12", None),
            ("/usr/local/bin/python3", None),
            ("/opt/bin/python3", None),
            ("/bin/python3", None),
            ("/srv/tools/python3", Some("/srv/tools")),
        ] {
            assert_eq!(
                interpreter_root(Path::new(path)),
                root.map(PathBuf::from),
                "{path}"
            );
        }
    }

    /// A build's command as it was before the check of the unit's
    /// directories was put in front: the helper, `relay`, and the rest.
    pub(crate) fn after_relay(command: &Exec) -> Exec {
        let at = command
            .argv
            .iter()
            .position(|a| a == "--")
            .expect("the list of directories ends");
        assert_eq!(command.argv[1], "mounted");
        let mut argv = vec![command.argv[0].clone()];
        argv.extend_from_slice(&command.argv[at + 1..]);
        Exec {
            argv,
            ..command.clone()
        }
    }

    pub(crate) fn build_params<'a>(
        procedure: Procedure,
        repository: Option<&'a str>,
    ) -> BuildParams<'a> {
        BuildParams {
            steps: &[],
            bundle: None,
            build_id: "018f2b7e-0000-7000-8000-000000000001".parse().unwrap(),
            user: Owner {
                uid: 61300,
                gid: 61300,
            },
            build_dir: dir("/data/builds/b", 2049, 21),
            environment: dir("/data/envs/k", 2049, 22),
            interpreter: Path::new("/opt/R/4.4.1/bin/R"),
            procedure,
            proxy_port: 3128,
            proxy_socket: Some(Path::new(
                "/run/openseat/b/018f2b7e-0000-7000-8000-000000000001/p",
            )),
            proxy_dir: Some(dir(
                "/run/openseat/b/018f2b7e-0000-7000-8000-000000000001",
                25,
                23,
            )),
            cpu: 4.0,
            memory_bytes: 8 << 30,
            timeout: Duration::from_secs(1800),
            uv: Path::new("/usr/lib/openseat/uv"),
            r_repository: repository,
            r_platform: "noble",
            renv_version: "1.1.5",
            resolve: None,
            rust: None,
            elixir: None,
        }
    }

    pub(crate) fn plan_step(
        command: &[&str],
        env: &[(&str, &str)],
    ) -> openseat_types::plan::PlanStep {
        openseat_types::plan::PlanStep {
            command: command.iter().map(|c| (*c).to_owned()).collect(),
            env: env
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn the_steps_of_a_plan_run_after_the_restore_in_the_same_unit_with_the_bundle_read_only() {
        let steps = [
            plan_step(
                &["/data/envs/k/bin/python", "/data/bundles/s/b/build.py"],
                &[("MODE", "release")],
            ),
            plan_step(&["/usr/bin/make", "-C", "/data/bundles/s/b"], &[]),
        ];
        let plain = build(&host(), &build_params(Procedure::PythonUvLock, None)).unwrap();
        let mut params = build_params(Procedure::PythonUvLock, None);
        params.steps = &steps;
        params.bundle = Some(dir("/data/bundles/s/b", 2049, 31));
        let unit = build(&host(), &params).unwrap();
        let commands = |unit: &Unit| match unit.get("ExecStartEx") {
            Some(Value::Exec(commands)) => commands.clone(),
            other => panic!("{other:?}"),
        };
        let (before, after) = (commands(&plain), commands(&unit));
        // The restore's commands come first; the steps follow in order.
        assert_eq!(after.len(), before.len() + 2);
        for (with, without) in after.iter().zip(&before) {
            assert_eq!(after_relay(with), after_relay(without));
        }
        let first = after_relay(&after[before.len()]);
        assert_eq!(
            first.argv[1..],
            [
                "relay",
                "3128",
                "/run/openseat/b/018f2b7e-0000-7000-8000-000000000001/p",
                "step",
                "1",
                "2",
                "MODE=release",
                "--",
                "/data/envs/k/bin/python",
                "/data/bundles/s/b/build.py"
            ]
        );
        let second = after_relay(&after[before.len() + 1]);
        assert_eq!(
            second.argv[4..],
            [
                "step",
                "2",
                "2",
                "--",
                "/usr/bin/make",
                "-C",
                "/data/bundles/s/b"
            ]
        );
        // Every command, the restore's too, checks the bundle's mount.
        for command in &after {
            assert!(
                command
                    .argv
                    .iter()
                    .any(|a| a.ends_with("/data/bundles/s/b")),
                "{command:?}"
            );
            // systemd expands nothing in a step's text.
            assert_eq!(command.flags, ["no-env-expand"]);
        }
        // The bundle is read-only; what the unit may write is unchanged,
        // and so is everything else about it.
        assert!(binds(&unit, "BindReadOnlyPaths").contains(&"/data/bundles/s/b".to_owned()));
        assert!(!binds(&plain, "BindReadOnlyPaths").contains(&"/data/bundles/s/b".to_owned()));
        assert_eq!(binds(&unit, "BindPaths"), binds(&plain, "BindPaths"));
        for property in &plain.properties {
            if !["ExecStartEx", "BindReadOnlyPaths"].contains(&property.name) {
                assert_eq!(
                    unit.get(property.name),
                    plain.get(property.name),
                    "{}",
                    property.name
                );
            }
        }
        assert_eq!(unit.properties.len(), plain.properties.len());
    }

    #[test]
    fn a_step_whose_program_is_outside_the_environment_the_bundle_and_usr_makes_no_unit() {
        let bundle = dir("/data/bundles/s/b", 2049, 31);
        let unit_of = |steps: &[openseat_types::plan::PlanStep], with_bundle: bool| {
            let mut params = build_params(Procedure::PythonUvLock, None);
            params.steps = steps;
            params.bundle = with_bundle.then_some(bundle);
            build(&host(), &params).map(|_| ())
        };
        for program in [
            "make",
            "./x",
            "/bin/sh",
            "/etc/passwd",
            "/usr",
            "/data/envs/k",
            "/data/envs/other/bin/python",
            "/data/bundles/s/other/x",
            "/data/envs/k/../../x",
            "/usr/../bin/sh",
            "/data/builds/b/project/x",
            "/run/openseat/helper.sock",
            "",
        ] {
            assert!(
                unit_of(&[plan_step(&[program], &[])], true).is_err(),
                "{program}"
            );
        }
        unit_of(&[plan_step(&["/usr/bin/true"], &[])], true).unwrap();
        // Steps without a bundle, a bundle without steps, too many steps,
        // a variable the unit sets itself.
        assert!(unit_of(&[plan_step(&["/usr/bin/true"], &[])], false).is_err());
        assert!(unit_of(&[], true).is_err());
        let many = vec![plan_step(&["/usr/bin/true"], &[]); 9];
        assert!(unit_of(&many, true).is_err());
        for name in [
            "PATH",
            "HTTPS_PROXY",
            "LD_PRELOAD",
            "UV_INDEX_URL",
            "A=B",
            "",
        ] {
            assert!(
                unit_of(&[plan_step(&["/usr/bin/true"], &[(name, "x")])], true).is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn a_build_writes_to_its_two_directories_and_reaches_only_its_proxys_socket() {
        let unit = build(&host(), &build_params(Procedure::PythonUvLock, None)).unwrap();
        assert_eq!(
            unit.name,
            "openseat-b-018f2b7e-0000-7000-8000-000000000001.service"
        );
        assert_eq!(
            binds(&unit, "BindPaths"),
            ["/data/builds/b", "/data/envs/k"]
        );
        assert_eq!(unit.get("Type"), Some(&Value::Str("oneshot".into())));
        assert_eq!(unit.get("User"), Some(&Value::Str("61300".into())));
        assert_eq!(unit.get("NoNewPrivileges"), Some(&Value::Bool(true)));
        assert_eq!(unit.get("CPUQuotaPerSecUSec"), Some(&Value::U64(4_000_000)));
        assert_eq!(unit.get("MemoryMax"), Some(&Value::U64(8 << 30)));
        assert_eq!(
            unit.get("TimeoutStartUSec"),
            Some(&Value::U64(1_800_000_000))
        );
        // An empty network namespace of its own: no way out by network.
        assert_eq!(unit.get("PrivateNetwork"), Some(&Value::Bool(true)));
        assert_eq!(unit.get("NetworkNamespacePath"), None);
        assert_eq!(
            unit.get("IPAddressDeny"),
            Some(&Value::Nets(vec![ANY_V4, ANY_V6]))
        );
        assert_eq!(nets(&unit, "IPAddressAllow"), ["127.0.0.0/8"]);
        // The way out is the proxy's socket: its directory and nothing
        // else of the runtime directory, read-only.
        let read_only = binds(&unit, "BindReadOnlyPaths");
        assert!(
            read_only.contains(&"/run/openseat/b/018f2b7e-0000-7000-8000-000000000001".to_owned())
        );
        assert!(
            !read_only
                .iter()
                .any(|p| p == "/run/openseat" || p == "/run")
        );
        let Some(Value::List(env)) = unit.get("Environment") else {
            panic!()
        };
        assert!(env.contains(&"HTTPS_PROXY=http://127.0.0.1:3128".to_owned()));
        assert!(env.contains(&"UV_CACHE_DIR=/data/builds/b/cache".to_owned()));
        assert!(env.contains(&"UV_PROJECT_ENVIRONMENT=/data/envs/k".to_owned()));
        assert!(env.contains(&"NO_PROXY=".to_owned()));
        let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
            panic!()
        };
        assert_eq!(commands.len(), 2);
        // Every command first checks the unit's three directories, and
        // then runs under the relay to the proxy's socket.
        let relay = [
            "/usr/lib/openseat/openseat-helper",
            "mounted",
            "2049:21:/data/builds/b",
            "2049:22:/data/envs/k",
            "25:23:/run/openseat/b/018f2b7e-0000-7000-8000-000000000001",
            "--",
            "relay",
            "3128",
            "/run/openseat/b/018f2b7e-0000-7000-8000-000000000001/p",
            "--",
        ];
        for command in commands {
            assert_eq!(command.path, "/usr/lib/openseat/openseat-helper");
            assert_eq!(command.argv[..10], relay);
        }
        let commands: Vec<Exec> = commands.iter().map(after_relay).collect();
        assert_eq!(
            commands[0].argv[5..],
            [
                "/usr/lib/openseat/uv",
                "venv",
                "--python",
                "/opt/R/4.4.1/bin/R",
                "/data/envs/k"
            ]
        );
        assert_eq!(commands[1].argv[6..8], ["sync", "--frozen"]);
        assert_eq!(commands[1].argv[5], "/usr/lib/openseat/uv");
        assert!(commands.iter().all(|c| c.flags == ["no-env-expand"]));
    }

    #[test]
    fn a_resolution_compiles_the_package_file_without_building_anything() {
        let mut params = build_params(Procedure::PythonPylock, None);
        params.interpreter = Path::new("/opt/python/3.12.4/bin/python3");
        params.resolve = Some("3.12.4");
        let unit = build(&host(), &params).unwrap();
        let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
            panic!()
        };
        let commands: Vec<Exec> = commands.iter().map(after_relay).collect();
        assert_eq!(commands.len(), 1);
        let argv = &commands[0].argv;
        let at = argv.iter().position(|a| a == "pip").unwrap();
        assert_eq!(
            argv[at..],
            [
                "pip",
                "compile",
                "requirements.txt",
                "--format",
                "pylock.toml",
                "--python",
                "/opt/python/3.12.4/bin/python3",
                "--python-version",
                "3.12.4",
                "--no-header",
                "--quiet",
                "-o",
                "/data/envs/k/pylock.toml",
            ]
        );
        let Some(Value::List(env)) = unit.get("Environment") else {
            panic!()
        };
        assert!(env.contains(&"UV_NO_CONFIG=1".to_owned()));
        assert!(!env.iter().any(|e| e.starts_with("VIRTUAL_ENV=")));
        // The sandbox of a build: no network but the relay to the proxy.
        let plain = build(&host(), &build_params(Procedure::PythonPylock, None)).unwrap();
        for name in [
            "PrivateNetwork",
            "IPAddressDeny",
            "IPAddressAllow",
            "TimeoutStartUSec",
        ] {
            assert_eq!(unit.get(name), plain.get(name), "{name}");
        }

        params.resolve = Some("3.12; id");
        assert!(build(&host(), &params).is_err());
        params.resolve = Some("3.12");
        params.procedure = Procedure::PythonUvLock;
        assert!(build(&host(), &params).is_err());
    }

    #[test]
    fn a_pylock_build_uses_pip_sync_and_an_r_build_needs_a_repository() {
        let unit = build(&host(), &build_params(Procedure::PythonPylock, None)).unwrap();
        let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
            panic!()
        };
        let commands: Vec<Exec> = commands.iter().map(after_relay).collect();
        assert_eq!(commands[1].argv[6..9], ["pip", "sync", "--require-hashes"]);
        let Some(Value::List(env)) = unit.get("Environment") else {
            panic!()
        };
        assert!(env.contains(&"VIRTUAL_ENV=/data/envs/k".to_owned()));

        let err = build(&host(), &build_params(Procedure::RRenv, None)).unwrap_err();
        assert!(err.contains("repositories.r"), "{err}");

        let hostile = "https://cran.example.com\"); system(\"id";
        let unit = build(&host(), &build_params(Procedure::RRenv, Some(hostile))).unwrap();
        let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
            panic!()
        };
        let commands: Vec<Exec> = commands.iter().map(after_relay).collect();
        assert_eq!(commands[0].argv[5], "/opt/R/4.4.1/bin/Rscript");
        // As the Hub's own procedure: R ignores the bundle's and the
        // user's start-up files, renv comes by its exact version, and the
        // host's site and user libraries are hidden.
        for command in &commands {
            assert_eq!(command.argv[6..8], ["--vanilla", "-e"]);
        }
        assert!(commands[0].argv[8].contains("renv_\", wanted, \".tar.gz"));
        assert!(commands[0].argv[8].contains("/src/contrib/Archive/renv/"));
        assert!(!commands[0].argv[8].contains("install.packages(\"renv\""));
        let Some(Value::List(env)) = unit.get("Environment") else {
            panic!()
        };
        for wanted in [
            "R_LIBS_SITE=/data/builds/b/bootstrap-lib",
            "R_LIBS_USER=/data/builds/b/bootstrap-lib",
            "RENV_PPM_PLATFORM=noble",
            "RENV_CONFIG_AUTOLOADER_ENABLED=FALSE",
            "RENV_CONFIG_CACHE_SYMLINKS=FALSE",
        ] {
            assert!(env.contains(&wanted.to_owned()), "{wanted}: {env:?}");
        }
        // The repository is an R string, whatever it holds.
        assert!(commands[0].argv[8].contains(r#"\"); system(\"id"#));
        assert!(binds(&unit, "BindReadOnlyPaths").contains(&"/opt/R/4.4.1".to_owned()));
    }

    fn probe_unit(profile: ProbeProfile, pids: Option<u32>) -> Unit {
        let arguments = vec!["first".to_owned(), "uid=61400".to_owned()];
        probe(
            &host(),
            &ProbeParams {
                name: "openseat-p-abc-first.service".to_owned(),
                profile,
                user: Owner {
                    uid: 61400,
                    gid: 61400,
                },
                writable: &[dir("/var/lib/openseat/probes/abc/a", 2049, 31)],
                read_only: &[dir("/var/lib/openseat/probes/abc/ro", 2049, 32)],
                arguments: &arguments,
                cpu: 0.2,
                memory_bytes: 64 << 20,
                pids,
            },
        )
    }

    /// The properties that make the sandbox, without those that name the
    /// unit's own paths, command and limits.
    fn sandbox_of(unit: &Unit) -> Vec<Property> {
        unit.properties
            .iter()
            .filter(|p| {
                ![
                    "Description",
                    "Type",
                    "ExecStartEx",
                    "WorkingDirectory",
                    "StandardInputFileDescriptor",
                    "RuntimeMaxUSec",
                    "TimeoutStartUSec",
                    "Environment",
                    "User",
                    "Group",
                    "BindReadOnlyPaths",
                    "BindPaths",
                    "TemporaryFileSystem",
                    "CPUQuotaPerSecUSec",
                    "MemoryMax",
                    "TasksMax",
                    // These name the unit's own network unit; compared
                    // apart.
                    "NetworkNamespacePath",
                    "BindsTo",
                    "After",
                ]
                .contains(&p.name)
            })
            .cloned()
            .collect()
    }

    #[test]
    fn a_probe_has_exactly_the_sandbox_of_what_it_stands_for() {
        let fixture = Fixture::new();
        for network in [Network::Allow, Network::Deny] {
            let probe = probe_unit(ProbeProfile::Instance(network), Some(24));
            let instance = fixture.unit(network, "/usr/bin/python3.12");
            assert_eq!(sandbox_of(&probe), sandbox_of(&instance), "{network:?}");
            assert_eq!(probe.get("User"), Some(&Value::Str("61400".into())));
            assert_eq!(probe.get("TasksMax"), Some(&Value::U64(24)));
            assert_eq!(probe.get("MemoryMax"), Some(&Value::U64(64 << 20)));
            // The same kind of network, each its own.
            let own = |unit: &Unit| {
                ["NetworkNamespacePath", "BindsTo", "After"].map(|name| unit.get(name).cloned())
            };
            if network == Network::Allow {
                assert_eq!(
                    own(&probe),
                    [
                        Some(Value::Str("/run/openseat-netns/p-abc-first".into())),
                        Some(Value::List(vec!["openseat-n-p-abc-first.service".into()])),
                        Some(Value::List(vec!["openseat-n-p-abc-first.service".into()])),
                    ]
                );
                assert!(own(&instance).iter().all(Option::is_some));
                // And the same resolver file.
                let resolv = |unit: &Unit| match unit.get("BindReadOnlyPaths") {
                    Some(Value::Binds(binds)) => binds
                        .iter()
                        .find(|b| b.destination == "/etc/resolv.conf")
                        .cloned(),
                    _ => None,
                };
                assert_eq!(resolv(&probe), resolv(&instance));
            } else {
                assert_eq!(own(&probe), [None, None, None]);
                assert_eq!(own(&instance), [None, None, None]);
            }
        }
        let probe = probe_unit(ProbeProfile::Build, None);
        let build = build(&host(), &build_params(Procedure::PythonUvLock, None)).unwrap();
        assert_eq!(sandbox_of(&probe), sandbox_of(&build));
        assert_eq!(probe.get("TasksMax"), None);
        // The command is the helper's own and takes nothing from a request.
        assert_eq!(
            probe.get("ExecStartEx"),
            Some(&Value::Exec(vec![Exec {
                path: "/usr/lib/openseat/openseat-helper".into(),
                argv: vec![
                    "/usr/lib/openseat/openseat-helper".into(),
                    "mounted".into(),
                    "2049:31:/var/lib/openseat/probes/abc/a".into(),
                    "2049:32:/var/lib/openseat/probes/abc/ro".into(),
                    "--".into(),
                    "probe-inside".into(),
                    "first".into(),
                    "uid=61400".into(),
                ],
                flags: vec!["no-env-expand".into()],
            }]))
        );
        // The run's tokens are not on that command line: they arrive on
        // standard input.
        assert_eq!(
            probe.get("StandardInputFileDescriptor"),
            Some(&Value::Fd(Handle::Environment))
        );
        assert_eq!(
            binds(&probe, "BindPaths"),
            ["/var/lib/openseat/probes/abc/a"]
        );
        assert!(
            binds(&probe, "BindReadOnlyPaths")
                .contains(&"/var/lib/openseat/probes/abc/ro".to_owned())
        );
    }

    #[test]
    fn temporary_directories_are_a_sixth_of_the_memory_limit_within_bounds() {
        assert_eq!(tmp_size(6 << 30), 1 << 30);
        assert_eq!(tmp_size(8 << 30), 1 << 30);
        assert_eq!(tmp_size(192 << 20), 32 << 20);
        assert_eq!(tmp_size(1 << 20), 16 << 20);
        assert_eq!(tmp_size(u64::MAX), 1 << 30);
    }

    /// Where the programs of a unit look for the host's list of certificate
    /// authorities, and every place its links lead through, one line for
    /// each layout of a distribution.
    #[test]
    fn every_unit_sees_the_certificate_authorities_of_the_host_and_no_key() {
        let fetch_start = rust_start(RustPhase::Fetch);
        let units = [
            (
                "fetch",
                rust_unit(&fetch_start, build_params(Procedure::RustCargo, None)).unwrap(),
            ),
            (
                "uv",
                build(&host(), &build_params(Procedure::PythonUvLock, None)).unwrap(),
            ),
            (
                "instance",
                Fixture::new().unit(Network::Allow, "/usr/bin/python3.12"),
            ),
            ("run", run_unit_with(Network::Allow, false, &[])),
        ];
        let layouts: [(&str, &[&str]); 5] = [
            (
                "Debian, Ubuntu",
                &[
                    "/etc/ssl/certs/ca-certificates.crt",
                    "/usr/share/ca-certificates",
                ],
            ),
            (
                "RHEL, Rocky, Fedora",
                &[
                    "/etc/ssl/certs",
                    "/etc/pki/tls/certs/ca-bundle.crt",
                    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
                ],
            ),
            (
                "RHEL, OpenSSL's own name",
                &[
                    "/etc/pki/tls/cert.pem",
                    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
                ],
            ),
            (
                "SUSE",
                &[
                    "/etc/ssl/ca-bundle.pem",
                    "/etc/ssl/certs",
                    "/var/lib/ca-certificates/ca-bundle.pem",
                ],
            ),
            (
                "Arch",
                &[
                    "/etc/ssl/certs/ca-certificates.crt",
                    "/etc/ca-certificates/extracted/tls-ca-bundle.pem",
                ],
            ),
        ];
        for (unit_name, unit) in &units {
            let shown = binds(unit, "BindReadOnlyPaths");
            for (layout, places) in layouts {
                for place in places {
                    assert!(
                        shown.iter().any(|bind| Path::new(place).starts_with(bind)),
                        "{unit_name}, {layout}: {place} is not shown"
                    );
                }
            }
            // Beside the authorities a host keeps keys, among them those of
            // its subscription.
            for secret in [
                "/etc/pki/tls/private",
                "/etc/pki/consumer",
                "/etc/pki/nssdb",
            ] {
                assert!(
                    !shown.iter().any(|bind| Path::new(secret).starts_with(bind)),
                    "{unit_name}: {secret} is shown"
                );
            }
        }
    }

    /// The operator's file is shown by its own name once: a place that is
    /// shown already is not mounted over.
    #[test]
    fn the_operators_certificate_file_is_shown_wherever_it_lies() {
        for (file, own_bind) in [
            ("/etc/site/ca.pem", true),
            ("/etc/pki/site/ca.pem", true),
            ("/etc/ssl/site-ca.crt", false),
            ("/etc/pki/tls/certs/ca-bundle.crt", false),
            ("/etc/pki/tls/cert.pem", false),
            ("/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem", false),
        ] {
            let mut host = host();
            host.build_env = vec![("SSL_CERT_FILE".to_owned(), file.to_owned())];
            let unit = build(&host, &build_params(Procedure::PythonUvLock, None)).unwrap();
            let Some(Value::List(env)) = unit.get("Environment") else {
                panic!()
            };
            assert!(env.contains(&format!("SSL_CERT_FILE={file}")), "{file}");
            let shown = binds(&unit, "BindReadOnlyPaths");
            let within: Vec<_> = shown
                .iter()
                .filter(|bind| Path::new(file).starts_with(bind))
                .collect();
            assert_eq!(within.len(), 1, "{file}: {within:?}");
            assert_eq!(within[0] == file && own_bind, own_bind, "{file}");
        }
    }

    #[test]
    fn only_the_three_tls_variables_pass_from_the_helper_to_builds() {
        let found = build_variables(
            [
                ("SSL_CERT_FILE", "/etc/site/ca.pem"),
                ("UV_NATIVE_TLS", "true"),
                ("UV_SYSTEM_CERTS", ""),
                ("HOME", "/root"),
                ("AWS_SECRET_ACCESS_KEY", "s3cret"),
                ("LD_PRELOAD", "/tmp/evil.so"),
            ]
            .into_iter()
            .map(|(n, v)| (n.to_owned(), v.to_owned())),
        );
        assert_eq!(
            found,
            [
                ("SSL_CERT_FILE".to_owned(), "/etc/site/ca.pem".to_owned()),
                ("UV_NATIVE_TLS".to_owned(), "true".to_owned()),
            ]
        );
        // A certificate path that is not plain is dropped, not bound.
        for bad in ["ca.pem", "/etc/../root/ca.pem", "/etc/./ca.pem"] {
            let found = build_variables([("SSL_CERT_FILE".to_owned(), bad.to_owned())].into_iter());
            assert!(found.is_empty(), "{bad}");
        }

        let mut host = host();
        host.build_env = vec![
            ("SSL_CERT_FILE".to_owned(), "/opt/site/ca.pem".to_owned()),
            ("UV_NATIVE_TLS".to_owned(), "true".to_owned()),
        ];
        let unit = build(&host, &build_params(Procedure::PythonUvLock, None)).unwrap();
        let Some(Value::List(env)) = unit.get("Environment") else {
            panic!()
        };
        assert!(env.contains(&"SSL_CERT_FILE=/opt/site/ca.pem".to_owned()));
        assert!(env.contains(&"UV_NATIVE_TLS=true".to_owned()));
        assert!(binds(&unit, "BindReadOnlyPaths").contains(&"/opt/site/ca.pem".to_owned()));
    }

    #[test]
    fn every_property_renders_to_the_type_systemd_documents() {
        let null = std::fs::File::open("/dev/null").unwrap();
        let handles = Handles {
            environment: Some(null.as_fd()),
            log: null.as_fd(),
            null: null.as_fd(),
        };
        let fixture = Fixture::new();
        let mut seen = std::collections::BTreeMap::new();
        let build = build(&host(), &build_params(Procedure::PythonUvLock, None)).unwrap();
        let start = rust_start(RustPhase::Fetch);
        let credentials = [("corp".to_owned(), PathBuf::from("/etc/openseat/corp.token"))];
        let with_token = rust_unit_with(
            &start,
            build_params(Procedure::RustCargo, None),
            &credentials,
        )
        .unwrap();
        for unit in [
            fixture.unit(Network::Allow, "/usr/bin/python3.12"),
            fixture.unit(Network::Deny, "/usr/bin/python3.12"),
            fixture.unit_with(Network::Deny, "/usr/bin/python3.12", &two_volumes()),
            build,
            with_token,
            network(&host(), "openseat-i-abcdefghijkl.service").unwrap(),
        ] {
            for (name, value) in render(&unit, handles).unwrap() {
                seen.insert(name, value.value_signature().to_string());
            }
        }
        for (name, signature) in [
            ("User", "s"),
            ("NoNewPrivileges", "b"),
            ("UMask", "u"),
            ("CapabilityBoundingSet", "t"),
            ("RestrictNamespaces", "t"),
            ("MemoryMax", "t"),
            ("CPUQuotaPerSecUSec", "t"),
            ("TasksMax", "t"),
            ("TimeoutStopUSec", "t"),
            ("SystemCallErrorNumber", "i"),
            ("SystemCallArchitectures", "as"),
            ("InaccessiblePaths", "as"),
            ("MemoryPressureWatch", "s"),
            ("Environment", "as"),
            ("SystemCallFilter", "(bas)"),
            ("RestrictAddressFamilies", "(bas)"),
            ("ExecStartEx", "a(sasas)"),
            ("BindPaths", "a(ssbt)"),
            ("BindReadOnlyPaths", "a(ssbt)"),
            ("TemporaryFileSystem", "a(ss)"),
            ("IPAddressDeny", "a(iayu)"),
            ("IPAddressAllow", "a(iayu)"),
            ("NetworkNamespacePath", "s"),
            ("BindsTo", "as"),
            ("After", "as"),
            ("ExecStartPreEx", "a(sasas)"),
            ("ExecStopPostEx", "a(sasas)"),
            ("DeviceAllow", "a(ss)"),
            ("DevicePolicy", "s"),
            ("LoadCredential", "a(ss)"),
            ("LimitCORE", "t"),
            ("StandardInputFileDescriptor", "h"),
            ("StandardOutputFileDescriptor", "h"),
            ("StandardErrorFileDescriptor", "h"),
            ("AppArmorProfile", "(bs)"),
            ("SupplementaryGroups", "as"),
        ] {
            assert_eq!(
                seen.get(name).map(String::as_str),
                Some(signature),
                "{name}"
            );
        }
    }

    /// One unit of every kind the helper starts.
    fn every_kind() -> Vec<Unit> {
        let fixture = Fixture::new();
        let mut units = vec![
            fixture.unit(Network::Allow, "/usr/bin/python3.12"),
            fixture.unit(Network::Deny, "/opt/python/3.13.1/bin/python3"),
            fixture.unit_with(Network::Deny, "/usr/bin/python3.12", &two_volumes()),
            network(&host(), "openseat-i-abcdefghijkl.service").unwrap(),
            network_removal(&host(), "openseat-i-abcdefghijkl.service").unwrap(),
            probe_unit(ProbeProfile::Instance(Network::Allow), Some(24)),
            probe_unit(ProbeProfile::Build, None),
        ];
        for procedure in [
            Procedure::PythonUvLock,
            Procedure::PythonPylock,
            Procedure::RRenv,
        ] {
            units
                .push(build(&host(), &build_params(procedure, Some("https://r.example"))).unwrap());
        }
        let start = rust_start(RustPhase::Fetch);
        let credentials = [("corp".to_owned(), PathBuf::from("/etc/openseat/corp.token"))];
        units.push(
            rust_unit_with(
                &start,
                build_params(Procedure::RustCargo, None),
                &credentials,
            )
            .unwrap(),
        );
        units.extend(unit_elixir::tests::both_phases());
        units.push(volume_step(
            &host(),
            Path::new("/var/lib/openseat/volumes"),
            VolumeId::new(),
            "{}".into(),
        ));
        units
    }

    #[test]
    fn the_version_is_read_from_what_each_distribution_reports() {
        assert_eq!(systemd_version("252-79.el9_9.1.rocky.0.1"), Some(252));
        assert_eq!(systemd_version("255.4-1ubuntu8.11"), Some(255));
        assert_eq!(systemd_version("257.9-1~deb13u1"), Some(257));
        assert_eq!(systemd_version("256~rc3"), Some(256));
        assert_eq!(systemd_version(" 254\n"), Some(254));
        for unreadable in [
            "",
            "v255",
            "-255",
            "systemd 255",
            "0",
            "99999999999999999999",
        ] {
            assert_eq!(systemd_version(unreadable), None, "{unreadable}");
        }
    }

    #[test]
    fn a_systemd_older_than_252_is_refused_with_the_reason() {
        for fine in [
            "252",
            "252-79.el9",
            "255.4-1ubuntu8.11",
            "257.9-1~deb13u1",
            "300",
        ] {
            assert_eq!(systemd_too_old(fine), None, "{fine}");
        }
        let why = systemd_too_old("251.4-1ubuntu7").expect("251 is too old");
        assert!(why.contains("systemd 251"), "{why}");
        assert!(why.contains("needs systemd 252 or later"), "{why}");
        assert!(systemd_too_old("249").is_some());
        // A version nobody can read is not taken for a new one.
        let why = systemd_too_old("unknown").expect("not a version");
        assert!(why.contains("`unknown`") && why.contains("252"), "{why}");
        assert!(systemd_too_old("").is_some());
    }

    #[test]
    fn systemd_252_gets_every_property_but_the_one_it_does_not_know() {
        for unit in every_kind() {
            let adapted = for_systemd(&unit, 252);
            assert_eq!(adapted.name, unit.name);
            assert!(
                !adapted.names().contains(&"MemoryPressureWatch"),
                "{}: systemd 252 refuses the whole unit for it",
                unit.name
            );
            // Nothing else is gone or changed, and the order is kept.
            let expected: Vec<Property> = unit
                .properties
                .iter()
                .filter(|p| p.name != "MemoryPressureWatch")
                .cloned()
                .collect();
            assert_eq!(adapted.properties, expected, "{}", unit.name);
        }
        // The same for 253, the last one without the property.
        let unit = Fixture::new().unit(Network::Deny, "/usr/bin/python3.12");
        assert!(
            !for_systemd(&unit, 253)
                .names()
                .contains(&"MemoryPressureWatch")
        );
        assert!(
            for_systemd(&unit, 254)
                .names()
                .contains(&"MemoryPressureWatch")
        );
    }

    #[test]
    fn a_runs_last_step_is_one_that_systemd_252_keeps_over_a_reload() {
        let run = run_unit_of(Network::Allow, false);
        let Some(Value::Exec(step)) = run.get("ExecStopPostEx") else {
            panic!("a run writes its result last")
        };
        for version in [252, 253, 254] {
            let adapted = for_systemd(&run, version);
            assert!(!adapted.names().contains(&"ExecStopPostEx"), "{version}");
            assert_eq!(
                adapted.get("ExecStopPost"),
                Some(&Value::PlainExec(step.clone()))
            );
            assert_eq!(
                adapted.get("PermissionsStartOnly"),
                Some(&Value::Bool(true))
            );
            // The program itself still runs as the space's user.
            assert_eq!(adapted.get("User"), run.get("User"));
            assert!(run.get("ExecStartPreEx").is_none(), "nothing else is freed");
        }
        assert_eq!(for_systemd(&run, 255), run);
        // The network's step needs its flag and stays.
        let network = network(&host(), "openseat-i-abcdefghijkl.service").unwrap();
        let adapted = for_systemd(&network, 252);
        assert_eq!(adapted.get("ExecStopPostEx"), network.get("ExecStopPostEx"));
        assert!(!adapted.names().contains(&"PermissionsStartOnly"));
    }

    #[test]
    fn systemd_255_gets_every_property_as_it_was_built() {
        for unit in every_kind() {
            assert_eq!(for_systemd(&unit, 255), unit, "{}", unit.name);
        }
        let unit = Fixture::new().unit(Network::Deny, "/usr/bin/python3.12");
        assert_eq!(
            for_systemd(&unit, 255).get("MemoryPressureWatch"),
            Some(&Value::Str("off".into()))
        );
    }

    #[test]
    fn systemd_257_gets_every_property_as_it_was_built() {
        for unit in every_kind() {
            assert_eq!(for_systemd(&unit, 257), unit, "{}", unit.name);
            // A later systemd too: the table only says when a property began.
            assert_eq!(for_systemd(&unit, 300), unit, "{}", unit.name);
        }
    }

    #[test]
    fn every_property_the_helper_sets_is_in_the_table_exactly_once() {
        for unit in every_kind() {
            for name in unit.names() {
                assert_eq!(
                    PROPERTIES.iter().filter(|row| row.name == name).count(),
                    1,
                    "`{name}` of {}: say in `PROPERTIES` which systemd knows it first",
                    unit.name
                );
            }
        }
        for pair in PROPERTIES.windows(2) {
            assert!(
                pair[0].name < pair[1].name,
                "{} is out of order",
                pair[1].name
            );
        }
        for row in PROPERTIES {
            assert!(row.first >= MINIMUM_SYSTEMD, "{}", row.name);
        }
    }

    #[test]
    fn no_supported_systemd_lacks_a_protection_and_a_missing_one_is_named() {
        // The helper's own table: from 252 on, nothing that protects is
        // left out; only refinements are.
        for version in MINIMUM_SYSTEMD..=257 {
            assert_eq!(protections_missing(version), [], "systemd {version}");
        }
        for row in PROPERTIES.iter().filter(|row| row.first > MINIMUM_SYSTEMD) {
            assert_eq!(row.without, Without::Nothing, "{}", row.name);
        }

        // A table in which a protection is newer than the host's systemd:
        // the property cannot be sent, and it is named, never passed over.
        let table = [
            Since {
                name: "PrivateIPC",
                first: 256,
                without: Without::Protection("units share System V IPC with the host"),
            },
            Since {
                name: "MemoryPressureWatch",
                first: 254,
                without: Without::Nothing,
            },
        ];
        let unit = Fixture::new().unit(Network::Deny, "/usr/bin/python3.12");
        let adapted = for_systemd_with(&unit, 255, &table);
        assert!(!adapted.names().contains(&"PrivateIPC"));
        assert!(adapted.names().contains(&"MemoryPressureWatch"));
        assert_eq!(adapted.properties.len(), unit.properties.len() - 1);
        assert_eq!(
            protections_missing_with(255, &table),
            [("PrivateIPC", "units share System V IPC with the host")]
        );
        assert_eq!(protections_missing_with(252, &table).len(), 1);
        assert_eq!(protections_missing_with(256, &table), []);
        assert_eq!(for_systemd_with(&unit, 256, &table), unit);
    }

    #[test]
    fn a_unit_that_needs_the_environment_file_does_not_render_without_it() {
        let null = std::fs::File::open("/dev/null").unwrap();
        let handles = Handles {
            environment: None,
            log: null.as_fd(),
            null: null.as_fd(),
        };
        let unit = Fixture::new().unit(Network::Deny, "/usr/bin/python3.12");
        assert!(render(&unit, handles).is_err());
    }
    const TOOLCHAIN: &str = "/usr/lib/rust-toolchains/1.97.0";

    fn rust_start(phase: RustPhase) -> RustStart {
        RustStart {
            phase,
            toolchain_dir: TOOLCHAIN.into(),
            host: "x86_64-unknown-linux-gnu".into(),
            package: None,
            bin: "hello".into(),
            features: Vec::new(),
            default_features: true,
            profile: "release".into(),
            registry_credentials: Vec::new(),
            cache: None,
        }
    }

    fn rust_unit<'a>(start: &'a RustStart, params: BuildParams<'a>) -> Result<Unit, String> {
        rust_unit_with(start, params, &[])
    }

    fn rust_unit_with<'a>(
        start: &'a RustStart,
        mut params: BuildParams<'a>,
        credentials: &'a [(String, PathBuf)],
    ) -> Result<Unit, String> {
        params.procedure = Procedure::RustCargo;
        params.interpreter = Path::new("/usr/lib/rust-toolchains/1.97.0/bin/cargo");
        params.rust = Some(RustUnit {
            start,
            toolchain: dir(TOOLCHAIN, 2049, 41),
            jobs: 4,
            disk_bytes: 20 << 30,
            registries: &[],
            credentials,
            crates: (start.cache == Some(RustCache::ScratchAndCrates))
                .then(|| dir("/data/cache/cargo/crates/b", 2049, 51)),
        });
        build(&host(), &params)
    }

    pub(crate) fn exec_of(unit: &Unit) -> Vec<Exec> {
        match unit.get("ExecStartEx") {
            Some(Value::Exec(commands)) => commands.clone(),
            other => panic!("{other:?}"),
        }
    }

    pub(crate) fn environment_of(unit: &Unit) -> Vec<String> {
        match unit.get("Environment") {
            Some(Value::List(env)) => env.clone(),
            other => panic!("{other:?}"),
        }
    }

    const SCRATCH: &str = "/data/builds/b";

    fn common_environment() -> Vec<String> {
        [
            "HOME=/data/builds/b/home",
            "TMPDIR=/data/builds/b/tmp",
            "PATH=/usr/lib/rust-toolchains/1.97.0/bin:/usr/bin:/bin",
            "LANG=C.UTF-8",
            "CARGO_HOME=/data/builds/b/cargo-home",
            "CARGO_TARGET_DIR=/data/builds/b/target",
            "RUSTC=/usr/lib/rust-toolchains/1.97.0/bin/rustc",
        ]
        .map(String::from)
        .to_vec()
    }

    /// What every Rust unit pins: the cargo is not run from the bundle's
    /// directory, no uv, and the toolchain is shown read-only and not
    /// writable.
    fn pin_rust_unit(unit: &Unit) {
        assert_eq!(
            unit.get("WorkingDirectory"),
            Some(&Value::Str(format!("{SCRATCH}/home")))
        );
        let Some(Value::List(unset)) = unit.get("UnsetEnvironment") else {
            panic!("no UnsetEnvironment");
        };
        for name in [
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTDOCFLAGS",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_BUILD_TARGET",
            "CARGO_BUILD_JOBS",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            "CARGO_REGISTRY_GLOBAL_CREDENTIAL_PROVIDERS",
            "CARGO_REGISTRY_CREDENTIAL_PROVIDER",
            "CARGO_NET_GIT_FETCH_WITH_CLI",
            "CARGO_HTTP_PROXY",
            "RUSTDOC",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
        ] {
            assert!(unset.iter().any(|n| n == name), "{name}");
        }
        // Nothing the unit sets itself is removed again.
        let Some(Value::List(env)) = unit.get("Environment") else {
            panic!()
        };
        for set in env {
            let name = set.split('=').next().unwrap();
            assert!(!unset.iter().any(|n| n == name), "{name}");
        }
        assert!(binds(unit, "BindReadOnlyPaths").contains(&TOOLCHAIN.to_owned()));
        assert!(!binds(unit, "BindPaths").contains(&TOOLCHAIN.to_owned()));
        assert!(!binds(unit, "BindReadOnlyPaths").contains(&"/opt/uv/uv".to_owned()));
        for command in exec_of(unit) {
            // Cargo reads the bundle's manifest by name.
            let manifest = format!("{SCRATCH}/project/Cargo.toml");
            let at = command.argv.iter().position(|a| a == "--manifest-path");
            if let Some(at) = at {
                assert_eq!(command.argv[at + 1], manifest);
            }
        }
    }

    #[test]
    fn the_fetch_unit_has_the_relay_the_toolchain_and_rustc() {
        let start = rust_start(RustPhase::Fetch);
        let mut params = build_params(Procedure::RustCargo, None);
        params.uv = Path::new("/opt/uv/uv");
        let unit = rust_unit(&start, params).unwrap();
        pin_rust_unit(&unit);
        let commands = exec_of(&unit);
        assert_eq!(commands.len(), 1);
        let argv = &commands[0].argv;
        let at = argv.iter().position(|a| a == "relay").unwrap();
        assert_eq!(
            argv[at..],
            [
                "relay",
                "3128",
                "/run/openseat/b/018f2b7e-0000-7000-8000-000000000001/p",
                "--",
                "/usr/lib/openseat/openseat-helper",
                "watch-disk",
                &(20u64 << 30).to_string(),
                "/data/builds/b",
                "/data/envs/k",
                "--",
                "/usr/lib/rust-toolchains/1.97.0/bin/cargo",
                "fetch",
                "--locked",
                "--manifest-path",
                "/data/builds/b/project/Cargo.toml",
                "--target",
                "x86_64-unknown-linux-gnu",
            ]
        );
        assert!(
            argv.contains(&"2049:41:/usr/lib/rust-toolchains/1.97.0".to_owned()),
            "{argv:?}"
        );
        // The allow-list of this phase, exactly: the proxy is the only extra.
        let proxy = "http://127.0.0.1:3128";
        let mut expected = common_environment();
        for name in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
        ] {
            expected.push(format!("{name}={proxy}"));
        }
        expected.extend(["NO_PROXY=".to_owned(), "no_proxy=".to_owned()]);
        assert_eq!(environment_of(&unit), expected);
    }

    fn bind_to(unit: &Unit, name: &str, destination: &str) -> Vec<String> {
        match unit.get(name) {
            Some(Value::Binds(binds)) => binds
                .iter()
                .filter(|b| b.destination == destination)
                .map(|b| {
                    assert!(!b.optional);
                    b.source.clone()
                })
                .collect(),
            other => panic!("{other:?}"),
        }
    }

    /// The unit of a build with a cache differs from the one without in its
    /// two places, and in nothing that confines it (D19, D20).
    #[test]
    fn a_cached_build_sees_its_scratch_and_its_crates_at_fixed_places() {
        for phase in [RustPhase::Fetch, RustPhase::Compile] {
            let plain = rust_start(phase);
            let plain = rust_unit(&plain, build_params(Procedure::RustCargo, None)).unwrap();
            for cache in [RustCache::Scratch, RustCache::ScratchAndCrates] {
                let crates = cache == RustCache::ScratchAndCrates;
                let start = RustStart {
                    cache: Some(cache),
                    ..rust_start(phase)
                };
                let unit = rust_unit(&start, build_params(Procedure::RustCargo, None)).unwrap();
                assert_eq!(
                    bind_to(&unit, "BindPaths", "/openseat-build/scratch"),
                    ["/data/builds/b"]
                );
                assert_eq!(
                    bind_to(&unit, "BindReadOnlyPaths", "/openseat-build/crates"),
                    vec!["/data/cache/cargo/crates/b"; usize::from(crates)]
                );
                // Those two binds and no other, and the scratch directory is
                // not at the host's path as well.
                let count = |unit: &Unit, name| match unit.get(name) {
                    Some(Value::Binds(binds)) => binds.len(),
                    _ => 0,
                };
                assert_eq!(count(&unit, "BindPaths"), count(&plain, "BindPaths"));
                assert_eq!(
                    count(&unit, "BindReadOnlyPaths"),
                    count(&plain, "BindReadOnlyPaths") + usize::from(crates)
                );
                assert!(bind_to(&unit, "BindPaths", "/data/builds/b").is_empty());
                assert_eq!(sandbox_of(&unit), sandbox_of(&plain));
                assert_eq!(
                    unit.get("TemporaryFileSystem"),
                    plain.get("TemporaryFileSystem")
                );
                // Nothing the build is told names the host's path of either.
                let commands = exec_of(&unit);
                let told = format!("{commands:?}{:?}", environment_of(&unit));
                assert!(!told.contains("/data/builds"), "{told}");
                assert!(!told.contains("/data/cache"), "{told}");
                assert_eq!(
                    unit.get("WorkingDirectory"),
                    Some(&Value::Str("/openseat-build/scratch/home".into()))
                );
                for command in &commands {
                    let argv = &command.argv;
                    let has = |text: &str| argv.iter().any(|a| a == text);
                    // What is mounted there is checked before anything runs.
                    assert!(has("2049:21:/openseat-build/scratch"), "{argv:?}");
                    assert_eq!(has("2049:51:/openseat-build/crates"), crates, "{argv:?}");
                    // And the disk watch counts both.
                    let watch = argv.iter().position(|a| a == "watch-disk").unwrap();
                    let mut dirs = vec!["/openseat-build/scratch", "/data/envs/k"];
                    dirs.extend(crates.then_some("/openseat-build/crates"));
                    dirs.push("--");
                    assert_eq!(argv[watch + 2..watch + 2 + dirs.len()], dirs);
                }
                let cargo = &commands[0].argv;
                let config = cargo.iter().position(|a| a == "--config");
                assert_eq!(config.is_some(), crates);
                if let Some(at) = config {
                    assert_eq!(cargo[at + 1], "/openseat-build/crates/config.toml");
                }
                // Cargo asks a directory of crates for every platform's.
                assert_eq!(
                    cargo.iter().any(|a| a == "--target"),
                    phase == RustPhase::Fetch && !crates
                );
            }
        }
    }

    #[test]
    fn nothing_else_is_shown_in_or_around_the_fixed_places() {
        let start = RustStart {
            cache: Some(RustCache::Scratch),
            ..rust_start(RustPhase::Fetch)
        };
        for at in ["/openseat-build", "/openseat-build/scratch/k", "/"] {
            let mut params = build_params(Procedure::RustCargo, None);
            params.environment = dir(at, 2049, 22);
            let why = rust_unit(&start, params).unwrap_err();
            assert!(why.contains("/openseat-build"), "{at}: {why}");
        }
        // Without a cache the places are names like any other.
        let mut params = build_params(Procedure::RustCargo, None);
        params.environment = dir("/openseat-build/k", 2049, 22);
        rust_unit(&rust_start(RustPhase::Fetch), params).unwrap();
        // Crates that the request did not name, and named ones that are not
        // there.
        for (cache, crates) in [
            (Some(RustCache::ScratchAndCrates), None),
            (Some(RustCache::Scratch), Some(dir("/c", 1, 2))),
            (None, Some(dir("/c", 1, 2))),
        ] {
            let start = RustStart {
                cache,
                ..rust_start(RustPhase::Compile)
            };
            let mut params = build_params(Procedure::RustCargo, None);
            params.interpreter = Path::new("/usr/lib/rust-toolchains/1.97.0/bin/cargo");
            params.rust = Some(RustUnit {
                start: &start,
                toolchain: dir(TOOLCHAIN, 2049, 41),
                jobs: 4,
                disk_bytes: 20 << 30,
                registries: &[],
                credentials: &[],
                crates,
            });
            assert!(build(&host(), &params).is_err(), "{cache:?}");
        }
    }

    #[test]
    fn the_compile_unit_has_no_network_no_relay_and_no_proxy() {
        let start = rust_start(RustPhase::Compile);
        let mut params = build_params(Procedure::RustCargo, None);
        params.uv = Path::new("/opt/uv/uv");
        let unit = rust_unit(&start, params).unwrap();
        pin_rust_unit(&unit);
        let commands = exec_of(&unit);
        assert_eq!(commands.len(), 2);
        for command in &commands {
            assert!(!command.argv.contains(&"relay".to_owned()), "{command:?}");
            assert_eq!(command.argv[1], "mounted");
            assert!(
                !command.argv.iter().any(|a| a.contains("/run/openseat/b/")),
                "{command:?}"
            );
        }
        assert!(
            commands[0].argv.ends_with(
                &[
                    "build",
                    "--frozen",
                    "--manifest-path",
                    "/data/builds/b/project/Cargo.toml",
                    "--profile",
                    "release",
                    "--bin",
                    "hello",
                    "--jobs",
                    "4"
                ]
                .map(String::from)
            ),
            "{:?}",
            commands[0].argv
        );
        assert!(
            commands[1].argv.ends_with(
                &[
                    "/usr/bin/install",
                    "-D",
                    "-m",
                    "0555",
                    "/data/builds/b/target/release/hello",
                    "/data/envs/k/bin/hello",
                ]
                .map(String::from)
            ),
            "{:?}",
            commands[1].argv
        );
        assert_eq!(unit.get("PrivateNetwork"), Some(&Value::Bool(true)));
        assert_eq!(families_of(&unit), ["AF_UNIX"]);
        assert!(unit.get("IPAddressAllow").is_none());
        assert_eq!(
            unit.get("IPAddressDeny"),
            Some(&Value::Nets(vec![ANY_V4, ANY_V6]))
        );
        let read_only = binds(&unit, "BindReadOnlyPaths");
        assert!(!read_only.iter().any(|p| p.starts_with("/run/openseat")));
        // The allow-list of this phase, exactly: no proxy variable at all.
        assert_eq!(environment_of(&unit), common_environment());
        // The selection reaches the command in order.
        let mut start = rust_start(RustPhase::Compile);
        start.package = Some("web".into());
        start.bin = "web-server".into();
        start.features = vec!["loud".into(), "a".into()];
        start.default_features = false;
        start.profile = "dev".into();
        let unit = rust_unit(&start, build_params(Procedure::RustCargo, None)).unwrap();
        let commands = exec_of(&unit);
        assert!(
            commands[0].argv.ends_with(
                &[
                    "build",
                    "--frozen",
                    "--manifest-path",
                    "/data/builds/b/project/Cargo.toml",
                    "--profile",
                    "dev",
                    "-p",
                    "web",
                    "--bin",
                    "web-server",
                    "--features",
                    "a,loud",
                    "--no-default-features",
                    "--jobs",
                    "4",
                ]
                .map(String::from)
            ),
            "{:?}",
            commands[0].argv
        );
        assert!(
            commands[1]
                .argv
                .contains(&"/data/builds/b/target/debug/web-server".to_owned())
        );
    }

    #[test]
    fn the_token_is_a_credential_of_the_fetch_unit_and_nothing_else() {
        let credentials = [("corp".to_owned(), PathBuf::from("/etc/openseat/corp.token"))];
        let fetch_start = rust_start(RustPhase::Fetch);
        let fetch = rust_unit_with(
            &fetch_start,
            build_params(Procedure::RustCargo, None),
            &credentials,
        )
        .unwrap();
        assert_eq!(
            fetch.get("LoadCredential"),
            Some(&Value::Credentials(vec![(
                "cargo-registry-corp".into(),
                "/etc/openseat/corp.token".into()
            )]))
        );
        // A core file could hold the token.
        assert_eq!(fetch.get("LimitCORE"), Some(&Value::U64(0)));
        // No other property holds the path or the name.
        for property in &fetch.properties {
            if property.name == "LoadCredential" {
                continue;
            }
            let text = format!("{:?}", property.value);
            assert!(
                !text.contains("corp") && !text.contains("openseat/corp.token"),
                "{}: {text}",
                property.name
            );
        }
        // The compile step is given none, even when the helper has them.
        let compile_start = rust_start(RustPhase::Compile);
        let mut params = build_params(Procedure::RustCargo, None);
        params.proxy_socket = None;
        params.proxy_dir = None;
        let compile = rust_unit_with(&compile_start, params, &credentials).unwrap();
        assert!(compile.get("LoadCredential").is_none());
        assert!(compile.get("LimitCORE").is_none());
        for property in &compile.properties {
            let text = format!("{:?}", property.value);
            assert!(!text.contains("corp"), "{}: {text}", property.name);
        }
        // No credentials: neither property.
        let plain = rust_unit(&fetch_start, build_params(Procedure::RustCargo, None)).unwrap();
        assert!(plain.get("LoadCredential").is_none());
        for name in ["CARGO_LOG", "CARGO_HTTP_DEBUG"] {
            let Some(Value::List(unset)) = plain.get("UnsetEnvironment") else {
                panic!()
            };
            assert!(unset.iter().any(|n| n == name), "{name}");
        }
    }

    #[test]
    fn every_registry_the_hub_knows_loses_its_credential_provider_variable() {
        let names = rust_unset(
            "x86_64-unknown-linux-gnu",
            &["my-corp".to_owned(), "b.c".to_owned()],
        );
        for name in [
            "CARGO_REGISTRIES_MY_CORP_CREDENTIAL_PROVIDER",
            "CARGO_REGISTRIES_B_C_CREDENTIAL_PROVIDER",
        ] {
            assert!(names.iter().any(|n| n == name), "{name}");
        }
    }

    #[test]
    fn a_python_build_keeps_its_uv_its_project_directory_and_its_environment() {
        let mut params = build_params(Procedure::PythonUvLock, None);
        params.uv = Path::new("/opt/uv/uv");
        let unit = build(&host(), &params).unwrap();
        assert!(binds(&unit, "BindReadOnlyPaths").contains(&"/opt/uv/uv".to_owned()));
        assert_eq!(
            unit.get("WorkingDirectory"),
            Some(&Value::Str(format!("{SCRATCH}/project")))
        );
        assert!(unit.get("UnsetEnvironment").is_none());
    }

    #[test]
    fn the_helper_refuses_a_selection_that_is_not_a_cargo_name() {
        type Change = Box<dyn Fn(&mut RustStart)>;
        let changes: Vec<Change> = vec![
            Box::new(|r| r.bin = "--config=x".into()),
            Box::new(|r| r.features = vec!["a,b".into()]),
            Box::new(|r| r.profile = "test".into()),
            Box::new(|r| r.package = Some("a b".into())),
        ];
        for change in changes {
            let mut start = rust_start(RustPhase::Compile);
            change(&mut start);
            let made = rust_unit(&start, build_params(Procedure::RustCargo, None));
            assert!(made.is_err(), "{start:?}");
        }
        // A Rust build with steps, or the procedure without its selection.
        let start = rust_start(RustPhase::Compile);
        let steps = [plan_step(&["/usr/bin/true"], &[])];
        let mut params = build_params(Procedure::RustCargo, None);
        params.steps = &steps;
        assert!(rust_unit(&start, params).is_err());
        assert!(build(&host(), &build_params(Procedure::RustCargo, None)).is_err());
    }
}
