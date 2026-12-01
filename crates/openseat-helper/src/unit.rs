//! The unit templates for instances, builds and probes: the sandbox, in
//! one place.
//!
//! NOT VERIFIED. The specification leaves the unit template open (stage 1,
//! section 6, question Q8) until experiments E1 to E11 have been run on an
//! Ubuntu 24.04 host. This machine has no systemd, so no unit built here
//! has ever been started. Every property below is a first attempt that
//! those experiments must confirm or change; none of it is an established
//! security boundary. What is tested here is only that a request yields
//! exactly the intended list of properties and that each renders to the
//! D-Bus type systemd documents for it.
//!
//! The intent of each group of properties, and the experiment that must
//! settle it:
//!
//! *   Identity: a numeric user and group chosen by the helper (E6).
//! *   Filesystem: an empty root (`TemporaryFileSystem=/`) plus the listed
//!     paths, so `/run/dbus` and the data directory are absent (E2).
//! *   Environment: not a property at all. The unit's standard input is
//!     the Hub's environment file, opened by the helper without following
//!     a link, and the unit's first program is this helper's `launch`
//!     command, which reads it and then runs the application (E1).
//! *   Socket: the instance's runtime directory is the only writable path
//!     outside its data and temporary directories; a default access list
//!     there plus `UMask=0007` lets the Hub open the socket (E3). Measured
//!     on this machine: with umask 022 the list alone does not.
//! *   Network: a private network namespace for `network = deny`; else
//!     address rules that deny loopback, link-local and the host's own
//!     addresses, and a rule that denies binding any port (E4). With
//!     `network = allow` an instance shares the host's namespace of
//!     abstract Unix sockets: a known gap E4 must measure.
//! *   Limits: cgroup CPU, memory and process limits (E5).
//! *   System calls: the `@system-service` allow-list (E7).
//! *   Output: appended to a log file the helper opened (E11 for rotation).

use crate::files::Owner;
use openseat_types::helper_protocol::Procedure;
use openseat_types::id::{BuildId, InstanceId};
use openseat_types::paths::{build_unit, instance_unit};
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
    /// `a(ssbt)`.
    Binds(Vec<Bind>),
    /// `a(ss)`: path and mount options.
    TmpFs(Vec<(String, String)>),
    /// `a(iayu)`.
    Nets(Vec<Net>),
    /// `a(iiqq)`: address family, protocol, number of ports, first port.
    /// All zero means any.
    BindRules(Vec<(i32, i32, u16, u16)>),
    /// `h`.
    Fd(Handle),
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

fn prop(name: &'static str, value: Value) -> Property {
    Property { name, value }
}

fn s(text: impl Into<String>) -> Value {
    Value::Str(text.into())
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// What the helper knows about its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    /// This program's path, which must be visible inside a unit.
    pub launcher: PathBuf,
    /// The host's own addresses, which no instance may connect to.
    pub addresses: Vec<Net>,
}

/// System paths every unit sees, read-only. Everything else of the host is
/// absent.
const SYSTEM_PATHS: [&str; 15] = [
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/alternatives",
    "/etc/ssl",
    "/etc/ca-certificates",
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

fn read_only_binds(extra: &[&Path]) -> Vec<Bind> {
    let mut binds = vec![Bind::same(Path::new("/usr"))];
    binds.extend(SYSTEM_PATHS.iter().map(|p| Bind::optional(p)));
    for path in extra {
        if !path.starts_with("/usr") && !binds.iter().any(|b| Path::new(&b.source) == *path) {
            binds.push(Bind::same(path));
        }
    }
    binds
}

const LOOPBACK_V4: Net = Net::new(IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 0)), 8);
const LOOPBACK_V6: Net = Net::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 128);
const LINK_LOCAL_V4: Net = Net::new(IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 0, 0)), 16);
const LINK_LOCAL_V6: Net = Net::new(
    IpAddr::V6(std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0)),
    10,
);
const ANY_V4: Net = Net::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);
const ANY_V6: Net = Net::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0);

/// The properties every unit has, whatever it runs.
fn sandbox(user: Owner, read_only: Vec<Bind>, writable: Vec<Bind>) -> Vec<Property> {
    use Value::{Bool, U32, U64};
    vec![
        // Identity. Numeric, chosen by the helper; no account is needed.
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
        prop(
            "TemporaryFileSystem",
            Value::TmpFs(vec![("/".to_owned(), "ro".to_owned())]),
        ),
        prop("BindReadOnlyPaths", Value::Binds(read_only)),
        prop("BindPaths", Value::Binds(writable)),
        prop("MountAPIVFS", Bool(true)),
        prop("PrivateTmp", Bool(true)),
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
                names: vec!["@system-service".to_owned()],
            },
        ),
        prop(
            "SystemCallArchitectures",
            Value::List(vec!["native".into()]),
        ),
        // EPERM, so that a refused call is an error and not a kill.
        prop("SystemCallErrorNumber", Value::I32(1)),
        // No port can be bound: every listener is a Unix socket.
        prop("SocketBindDeny", Value::BindRules(vec![(0, 0, 0, 0)])),
        // Output goes to a file, never to a pipe someone must keep open.
        prop("StandardOutputFileDescriptor", Value::Fd(Handle::Log)),
        prop("StandardErrorFileDescriptor", Value::Fd(Handle::Log)),
        // Ending: the whole control group, by force after a short wait.
        prop("KillMode", s("control-group")),
        prop("SendSIGKILL", Bool(true)),
        prop("TimeoutStopUSec", U64(2_000_000)),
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

fn families(names: &[&str]) -> Property {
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
    pub bundle: &'a Path,
    pub environment: &'a Path,
    pub interpreter: &'a Path,
    pub data: &'a Path,
    pub run_dir: &'a Path,
    pub workdir: &'a Path,
    pub command: &'a [String],
    pub limits: &'a Limits,
    pub network: Network,
}

/// The unit of an instance.
pub fn instance(host: &Host, p: &InstanceParams<'_>) -> Unit {
    let root = interpreter_root(p.interpreter);
    let mut extra: Vec<&Path> = vec![&host.launcher];
    if let Some(root) = &root {
        extra.push(root);
    }
    extra.extend([p.bundle, p.environment]);
    let writable = vec![Bind::same(p.data), Bind::same(p.run_dir)];

    let mut argv = vec![
        path_text(&host.launcher),
        "launch".to_owned(),
        "--".to_owned(),
    ];
    argv.extend(p.command.iter().cloned());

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
    properties.extend(sandbox(p.user, read_only_binds(&extra), writable));
    properties.extend(limits(
        p.limits.cpu,
        p.limits.memory.as_bytes(),
        Some(p.limits.pids),
    ));
    match p.network {
        Network::Deny => {
            // A network namespace of its own: no route anywhere, and no
            // other unit's abstract sockets.
            properties.push(prop("PrivateNetwork", Value::Bool(true)));
            properties.push(families(&["AF_UNIX"]));
        }
        Network::Allow => {
            let mut denied = vec![LOOPBACK_V4, LOOPBACK_V6, LINK_LOCAL_V4, LINK_LOCAL_V6];
            for net in &host.addresses {
                if !denied.contains(net) {
                    denied.push(*net);
                }
            }
            properties.push(prop("PrivateNetwork", Value::Bool(false)));
            properties.push(families(&["AF_UNIX", "AF_INET", "AF_INET6"]));
            properties.push(prop("IPAddressDeny", Value::Nets(denied)));
        }
    }
    Unit {
        name: instance_unit(p.instance_id),
        properties,
    }
}

/// The values of a build's unit. Limits and tools come from the helper's
/// configuration, not from the request.
#[derive(Clone, Debug)]
pub struct BuildParams<'a> {
    pub build_id: BuildId,
    pub user: Owner,
    /// The scratch directory, with `project`, `cache`, `home` and `tmp`.
    pub build_dir: &'a Path,
    /// The environment directory being built.
    pub environment: &'a Path,
    pub interpreter: &'a Path,
    pub procedure: Procedure,
    pub proxy_port: u16,
    pub cpu: f64,
    pub memory_bytes: u64,
    pub timeout: Duration,
    pub uv: &'a Path,
    pub r_repository: Option<&'a str>,
    pub renv_version: &'a str,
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
    let environment = path_text(p.environment);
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
            let bootstrap = r_string(&path_text(&p.build_dir.join("bootstrap-lib")));
            let library = r_string(&path_text(&p.environment.join("library")));
            let repo = r_string(repository);
            let wanted = r_string(p.renv_version);
            let agent = "options(HTTPUserAgent = sprintf(\"R/%s R (%s)\", getRversion(), \
                         paste(getRversion(), R.version[[\"platform\"]], R.version[[\"arch\"]], \
                         R.version[[\"os\"]])))";
            let install = format!(
                "{agent}; options(repos = c(CRAN = {repo})); \
                 install.packages(\"renv\", lib = {bootstrap}); \
                 got <- as.character(utils::packageVersion(\"renv\", lib.loc = {bootstrap})); \
                 if (got != {wanted}) stop(\"the repository gave renv \", got, \", the server wants \", {wanted})"
            );
            let restore = format!(
                "{agent}; library(renv, lib.loc = {bootstrap}); \
                 renv::restore(lockfile = \"renv.lock\", library = {library}, prompt = FALSE, clean = TRUE)"
            );
            let step = |code: String| exec(&rscript, vec!["--vanilla".into(), "-e".into(), code]);
            Ok(vec![step(install), step(restore)])
        }
    }
}

/// The whole environment of a build's commands. It holds no secret, so it
/// may be a unit property.
fn build_environment(p: &BuildParams<'_>) -> Vec<String> {
    let dir = |name: &str| path_text(&p.build_dir.join(name));
    let proxy = format!("http://127.0.0.1:{}", p.proxy_port);
    let mut env = vec![
        format!("HOME={}", dir("home")),
        format!("TMPDIR={}", dir("tmp")),
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
        "LANG=C.UTF-8".to_owned(),
    ];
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
    let environment = path_text(p.environment);
    match p.procedure {
        Procedure::PythonUvLock | Procedure::PythonPylock => {
            env.push(format!("UV_CACHE_DIR={}", dir("cache")));
            env.push("UV_LINK_MODE=copy".to_owned());
            env.push("UV_PYTHON_DOWNLOADS=never".to_owned());
            env.push("UV_NO_CONFIG=1".to_owned());
            env.push("UV_NO_PROGRESS=1".to_owned());
            if p.procedure == Procedure::PythonPylock {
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
            env.push("RENV_CONFIG_AUTOLOADER_ENABLED=FALSE".to_owned());
        }
    }
    env
}

/// The unit of an environment build. Fails only when the configuration
/// lacks what the procedure needs.
///
/// KNOWN GAP: the build must reach its proxy on the host's loopback
/// address, and systemd's address rules have no port. So this unit can
/// connect to every loopback port of the host, not only to its proxy.
/// Experiment E4 must find a way to narrow it (for example a network
/// namespace with one forwarded port) before this is a boundary.
pub fn build(_host: &Host, p: &BuildParams<'_>) -> Result<Unit, String> {
    let commands = build_commands(p)?;
    let root = interpreter_root(p.interpreter);
    let mut extra: Vec<&Path> = vec![p.uv];
    if let Some(root) = &root {
        extra.push(root);
    }
    let writable = vec![Bind::same(p.build_dir), Bind::same(p.environment)];
    let timeout = u64::try_from(p.timeout.as_micros()).unwrap_or(u64::MAX);
    let mut properties = vec![
        prop(
            "Description",
            s(format!("True Open Seat environment build {}", p.build_id)),
        ),
        // One command after the other; the first failure ends the build.
        prop("Type", s("oneshot")),
        prop("ExecStartEx", Value::Exec(commands)),
        prop(
            "WorkingDirectory",
            s(path_text(&p.build_dir.join("project"))),
        ),
        prop("Environment", Value::List(build_environment(p))),
        prop("StandardInputFileDescriptor", Value::Fd(Handle::Null)),
        // For a oneshot unit the commands run while it starts.
        prop("TimeoutStartUSec", Value::U64(timeout)),
    ];
    properties.extend(sandbox(p.user, read_only_binds(&extra), writable));
    properties.extend(limits(p.cpu, p.memory_bytes, None));
    properties.push(prop("PrivateNetwork", Value::Bool(false)));
    properties.push(families(&["AF_UNIX", "AF_INET", "AF_INET6"]));
    properties.push(prop("IPAddressDeny", Value::Nets(vec![ANY_V4, ANY_V6])));
    properties.push(prop(
        "IPAddressAllow",
        Value::Nets(vec![Net::host(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))]),
    ));
    Ok(Unit {
        name: build_unit(p.build_id),
        properties,
    })
}

/// A forbidden action a probe unit attempts. The probe passes when the
/// action fails.
///
/// DRAFT: the request format has no operation that starts a probe yet, so
/// nothing reaches this template. It is here because the sandbox belongs
/// in one place and `openseat-hub check` will need it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// Read the Hub's database.
    ReadDatabase,
    /// See the system bus socket.
    SystemBus,
    /// Connect to the host's loopback address.
    ConnectLoopback,
    /// See a process that is not the probe's own.
    ListProcesses,
}

impl Probe {
    pub const ALL: [Probe; 4] = [
        Probe::ReadDatabase,
        Probe::SystemBus,
        Probe::ConnectLoopback,
        Probe::ListProcesses,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Probe::ReadDatabase => "read-database",
            Probe::SystemBus => "system-bus",
            Probe::ConnectLoopback => "connect-loopback",
            Probe::ListProcesses => "list-processes",
        }
    }

    /// A shell command that succeeds when the forbidden action succeeded.
    fn attempt(self, database: &Path) -> String {
        match self {
            // The path is the helper's own, from its configuration.
            Probe::ReadDatabase => format!("test -e '{}'", path_text(database)),
            Probe::SystemBus => "test -e /run/dbus/system_bus_socket".to_owned(),
            Probe::ConnectLoopback => "exec 3<>/dev/tcp/127.0.0.1/22".to_owned(),
            Probe::ListProcesses => "test -e /proc/1/cmdline".to_owned(),
        }
    }
}

/// The unit of a probe: the sandbox of an instance with `network = allow`,
/// no bundle, and one fixed command. `database` must not contain a quote.
pub fn probe(host: &Host, probe: Probe, user: Owner, database: &Path, scratch: &Path) -> Unit {
    let attempt = probe.attempt(database);
    // Exit 0 when the action was refused.
    let script = format!("if ( {attempt} ) 2>/dev/null; then exit 1; else exit 0; fi");
    let mut properties = vec![
        prop(
            "Description",
            s(format!("True Open Seat probe {}", probe.name())),
        ),
        prop("Type", s("oneshot")),
        prop(
            "ExecStartEx",
            Value::Exec(vec![Exec {
                path: "/bin/bash".to_owned(),
                argv: vec!["/bin/bash".to_owned(), "-c".to_owned(), script],
                flags: vec!["no-env-expand".to_owned()],
            }]),
        ),
        prop("StandardInputFileDescriptor", Value::Fd(Handle::Null)),
        prop("TimeoutStartUSec", Value::U64(10_000_000)),
    ];
    properties.extend(sandbox(
        user,
        read_only_binds(&[]),
        vec![Bind::same(scratch)],
    ));
    properties.extend(limits(0.5, 64 * 1024 * 1024, Some(16)));
    let mut denied = vec![LOOPBACK_V4, LOOPBACK_V6, LINK_LOCAL_V4, LINK_LOCAL_V6];
    denied.extend(host.addresses.iter().copied());
    properties.push(prop("PrivateNetwork", Value::Bool(false)));
    properties.push(families(&["AF_UNIX", "AF_INET", "AF_INET6"]));
    properties.push(prop("IPAddressDeny", Value::Nets(denied)));
    Unit {
        name: format!("openseat-p-{}.service", probe.name()),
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
            Value::TmpFs(mounts) => V::from(mounts.clone()),
            Value::Nets(nets) => V::from(
                nets.iter()
                    .map(|n| match n.address {
                        // AF_INET and AF_INET6.
                        IpAddr::V4(a) => (2i32, a.octets().to_vec(), u32::from(n.prefix)),
                        IpAddr::V6(a) => (10i32, a.octets().to_vec(), u32::from(n.prefix)),
                    })
                    .collect::<Vec<_>>(),
            ),
            Value::BindRules(rules) => V::from(rules.clone()),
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
mod tests {
    use super::*;
    use openseat_types::units::ByteSize;
    use std::os::fd::AsFd;

    fn host() -> Host {
        Host {
            launcher: "/usr/lib/openseat/openseat-helper".into(),
            addresses: vec![Net::host("192.0.2.10".parse().unwrap())],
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
            instance(
                &host(),
                &InstanceParams {
                    instance_id: &self.id,
                    user: Owner {
                        uid: 61200,
                        gid: 61200,
                    },
                    bundle: Path::new("/var/lib/openseat/bundles/s/b"),
                    environment: Path::new("/var/lib/openseat/envs/k"),
                    interpreter: Path::new(interpreter),
                    data: Path::new("/var/lib/openseat/spaces/s/data"),
                    run_dir: Path::new("/run/openseat/i/abcdefghijkl"),
                    workdir: Path::new("/var/lib/openseat/bundles/s/b/app"),
                    command: &self.command,
                    limits: &self.limits,
                    network,
                },
            )
        }
    }

    fn binds(unit: &Unit, name: &str) -> Vec<String> {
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
                "PrivateTmp",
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
                "SystemCallArchitectures",
                "SystemCallErrorNumber",
                "SocketBindDeny",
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
        assert_eq!(unit.get("PrivateTmp"), Some(&Value::Bool(true)));
        assert_eq!(
            unit.get("TemporaryFileSystem"),
            Some(&Value::TmpFs(vec![("/".into(), "ro".into())]))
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
            unit.get("SystemCallFilter"),
            Some(&Value::Filter {
                allow: true,
                names: vec!["@system-service".into()]
            })
        );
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
            let system = SYSTEM_PATHS.contains(&bind.source.as_str());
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

    #[test]
    fn network_deny_is_a_private_namespace_and_allow_denies_the_hosts_addresses() {
        let fixture = Fixture::new();
        let deny = fixture.unit(Network::Deny, "/usr/bin/python3.12");
        assert_eq!(deny.get("PrivateNetwork"), Some(&Value::Bool(true)));
        assert_eq!(deny.get("IPAddressDeny"), None);
        assert_eq!(
            deny.get("RestrictAddressFamilies"),
            Some(&Value::Filter {
                allow: true,
                names: vec!["AF_UNIX".into()]
            })
        );

        let allow = fixture.unit(Network::Allow, "/usr/bin/python3.12");
        assert_eq!(allow.get("PrivateNetwork"), Some(&Value::Bool(false)));
        let Some(Value::Nets(denied)) = allow.get("IPAddressDeny") else {
            panic!()
        };
        let text: Vec<String> = denied
            .iter()
            .map(|n| format!("{}/{}", n.address, n.prefix))
            .collect();
        assert_eq!(
            text,
            [
                "127.0.0.0/8",
                "::1/128",
                "169.254.0.0/16",
                "fe80::/10",
                "192.0.2.10/32"
            ]
        );
        // Neither may bind a port.
        for unit in [&deny, &allow] {
            assert_eq!(
                unit.get("SocketBindDeny"),
                Some(&Value::BindRules(vec![(0, 0, 0, 0)]))
            );
        }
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

    fn build_params<'a>(procedure: Procedure, repository: Option<&'a str>) -> BuildParams<'a> {
        BuildParams {
            build_id: "018f2b7e-0000-7000-8000-000000000001".parse().unwrap(),
            user: Owner {
                uid: 61300,
                gid: 61300,
            },
            build_dir: Path::new("/data/builds/b"),
            environment: Path::new("/data/envs/k"),
            interpreter: Path::new("/opt/R/4.4.1/bin/R"),
            procedure,
            proxy_port: 40123,
            cpu: 4.0,
            memory_bytes: 8 << 30,
            timeout: Duration::from_secs(1800),
            uv: Path::new("/usr/lib/openseat/uv"),
            r_repository: repository,
            renv_version: "1.1.5",
        }
    }

    #[test]
    fn a_build_writes_to_its_two_directories_and_reaches_only_loopback() {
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
        assert_eq!(
            unit.get("IPAddressDeny"),
            Some(&Value::Nets(vec![ANY_V4, ANY_V6]))
        );
        assert_eq!(
            unit.get("IPAddressAllow"),
            Some(&Value::Nets(vec![Net::host("127.0.0.1".parse().unwrap())]))
        );
        let Some(Value::List(env)) = unit.get("Environment") else {
            panic!()
        };
        assert!(env.contains(&"HTTPS_PROXY=http://127.0.0.1:40123".to_owned()));
        assert!(env.contains(&"UV_CACHE_DIR=/data/builds/b/cache".to_owned()));
        assert!(env.contains(&"UV_PROJECT_ENVIRONMENT=/data/envs/k".to_owned()));
        assert!(env.contains(&"NO_PROXY=".to_owned()));
        let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
            panic!()
        };
        assert_eq!(commands.len(), 2);
        assert_eq!(
            commands[0].argv,
            [
                "/usr/lib/openseat/uv",
                "venv",
                "--python",
                "/opt/R/4.4.1/bin/R",
                "/data/envs/k"
            ]
        );
        assert_eq!(commands[1].argv[1..3], ["sync", "--frozen"]);
        assert!(commands.iter().all(|c| c.flags == ["no-env-expand"]));
    }

    #[test]
    fn a_pylock_build_uses_pip_sync_and_an_r_build_needs_a_repository() {
        let unit = build(&host(), &build_params(Procedure::PythonPylock, None)).unwrap();
        let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
            panic!()
        };
        assert_eq!(commands[1].argv[1..4], ["pip", "sync", "--require-hashes"]);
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
        assert_eq!(commands[0].path, "/opt/R/4.4.1/bin/Rscript");
        // The repository is an R string, whatever it holds.
        assert!(commands[0].argv[3].contains(r#"\"); system(\"id"#));
        assert!(binds(&unit, "BindReadOnlyPaths").contains(&"/opt/R/4.4.1".to_owned()));
    }

    #[test]
    fn a_probe_runs_one_fixed_command_in_the_same_sandbox() {
        for kind in Probe::ALL {
            let unit = probe(
                &host(),
                kind,
                Owner {
                    uid: 61400,
                    gid: 61400,
                },
                Path::new("/var/lib/openseat/hub.db"),
                Path::new("/var/lib/openseat/probes/x"),
            );
            assert_eq!(unit.name, format!("openseat-p-{}.service", kind.name()));
            assert_eq!(unit.get("NoNewPrivileges"), Some(&Value::Bool(true)));
            assert_eq!(unit.get("User"), Some(&Value::Str("61400".into())));
            assert!(unit.get("TemporaryFileSystem").is_some());
        }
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
        for unit in [
            fixture.unit(Network::Allow, "/usr/bin/python3.12"),
            fixture.unit(Network::Deny, "/usr/bin/python3.12"),
            build,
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
            ("Environment", "as"),
            ("SystemCallFilter", "(bas)"),
            ("RestrictAddressFamilies", "(bas)"),
            ("ExecStartEx", "a(sasas)"),
            ("BindPaths", "a(ssbt)"),
            ("BindReadOnlyPaths", "a(ssbt)"),
            ("TemporaryFileSystem", "a(ss)"),
            ("IPAddressDeny", "a(iayu)"),
            ("IPAddressAllow", "a(iayu)"),
            ("SocketBindDeny", "a(iiqq)"),
            ("StandardInputFileDescriptor", "h"),
            ("StandardOutputFileDescriptor", "h"),
            ("StandardErrorFileDescriptor", "h"),
        ] {
            assert_eq!(
                seen.get(name).map(String::as_str),
                Some(signature),
                "{name}"
            );
        }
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
}
