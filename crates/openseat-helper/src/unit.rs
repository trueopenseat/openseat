//! The unit templates for instances, builds and probes: the sandbox, in
//! one place.
//!
//! Each group of properties was run against systemd 255 of Ubuntu 24.04
//! (experiments E1 to E7, E11; `docs/research/experiments-systemd.md` in
//! the specification repository). That systemd ran in private PID and
//! mount namespaces of a virtual machine whose control groups have no
//! memory, pids or cpu controller. So the limits below were accepted by
//! systemd and were NOT seen to be enforced (E5), and nothing here has
//! run on a normally booted host. `request::Helper::probe` measures on
//! each host what really holds.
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
//! *   Socket: the instance's runtime directory is the only writable path
//!     outside its data and temporary directories; a default access list
//!     there plus `UMask=0007` lets the Hub open the socket (E3). Verified.
//! *   Network: a private network namespace for `network = deny`
//!     (verified); else address rules that deny loopback, link-local and
//!     the host's own addresses (verified). With `network = allow` a unit
//!     can still listen on a TCP port and reach abstract Unix sockets:
//!     NOT solved, see `instance_network` (E4).
//! *   Limits: cgroup CPU, memory and process limits (E5). NOT verified.
//! *   System calls: the `@system-service` allow-list (E7). Verified with
//!     FastAPI, numpy, pandas and Shiny for Python.
//! *   Output: appended to a log file the helper opened; the Hub can
//!     rotate it by copying and truncating (E11).
//! *   Temporary files: private, memory-backed, size-limited (E11).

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
    /// Variables of the helper's own environment that builds get too:
    /// what an operator sets on the helper's service at a site whose
    /// network inspects TLS. See `build_variables`.
    pub build_env: Vec<(String, String)>,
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
                names: vec!["@system-service".to_owned()],
            },
        ),
        prop(
            "SystemCallArchitectures",
            Value::List(vec!["native".into()]),
        ),
        // EPERM, so that a refused call is an error and not a kill.
        prop("SystemCallErrorNumber", Value::I32(1)),
        // Meant to stop a unit from binding a port. Found by experiment
        // (E4): Ubuntu 24.04 builds systemd without the BPF framework, so
        // this is accepted and has NO effect there. It stays for hosts
        // where it works; the probe measures what really holds.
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
    properties.extend(sandbox(
        p.user,
        read_only_binds(&extra),
        writable,
        tmp_size(p.limits.memory.as_bytes()),
    ));
    properties.extend(limits(
        p.limits.cpu,
        p.limits.memory.as_bytes(),
        Some(p.limits.pids),
    ));
    properties.extend(instance_network(host, p.network));
    Unit {
        name: instance_unit(p.instance_id),
        properties,
    }
}

/// The network properties of an instance.
///
/// KNOWN GAPS with `network = allow`, measured in experiment E4 on Ubuntu
/// 24.04: the unit shares the host's network namespace, so it can listen
/// on a TCP port (`SocketBindDeny` has no effect there) and can reach the
/// abstract Unix sockets of the host and of other such units. The probe
/// reports both, and the Hub then does not count `network_policy` and
/// `peer_isolation` as present.
fn instance_network(host: &Host, network: Network) -> Vec<Property> {
    match network {
        // A network namespace of its own: no route anywhere, and no
        // other unit's abstract sockets.
        Network::Deny => vec![
            prop("PrivateNetwork", Value::Bool(true)),
            families(&["AF_UNIX"]),
        ],
        Network::Allow => {
            let mut denied = vec![LOOPBACK_V4, LOOPBACK_V6, LINK_LOCAL_V4, LINK_LOCAL_V6];
            for net in &host.addresses {
                if !denied.contains(net) {
                    denied.push(*net);
                }
            }
            vec![
                prop("PrivateNetwork", Value::Bool(false)),
                families(&["AF_UNIX", "AF_INET", "AF_INET6"]),
                prop("IPAddressDeny", Value::Nets(denied)),
            ]
        }
    }
}

/// The network properties of a build: its proxy on the loopback address
/// and nothing else.
///
/// KNOWN GAP: systemd's address rules have no port, so a build can connect
/// to every loopback port of the host, not only to its proxy (E4).
fn build_network() -> Vec<Property> {
    vec![
        prop("PrivateNetwork", Value::Bool(false)),
        families(&["AF_UNIX", "AF_INET", "AF_INET6"]),
        prop("IPAddressDeny", Value::Nets(vec![ANY_V4, ANY_V6])),
        prop(
            "IPAddressAllow",
            Value::Nets(vec![Net::host(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))]),
        ),
    ]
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
    /// `repositories.r_platform`; empty when not set.
    pub r_platform: &'a str,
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
pub fn build(host: &Host, p: &BuildParams<'_>) -> Result<Unit, String> {
    let commands = build_commands(p)?;
    let root = interpreter_root(p.interpreter);
    let mut extra: Vec<&Path> = vec![p.uv];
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
        && !file.starts_with("/etc/ssl")
        && !file.starts_with("/etc/ca-certificates")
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
        prop("Environment", Value::List(environment)),
        prop("StandardInputFileDescriptor", Value::Fd(Handle::Null)),
        // For a oneshot unit the commands run while it starts.
        prop("TimeoutStartUSec", Value::U64(timeout)),
    ];
    properties.extend(sandbox(
        p.user,
        read_only_binds(&extra),
        writable,
        tmp_size(p.memory_bytes),
    ));
    properties.extend(limits(p.cpu, p.memory_bytes, None));
    properties.extend(build_network());
    Ok(Unit {
        name: build_unit(p.build_id),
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
    pub writable: &'a [&'a Path],
    /// Further paths the probe sees read-only, as an instance sees its
    /// bundle and environment.
    pub read_only: &'a [&'a Path],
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
    let mut argv = vec![launcher.clone(), "probe-inside".to_owned()];
    argv.extend(p.arguments.iter().cloned());
    let mut extra: Vec<&Path> = vec![&host.launcher];
    extra.extend(p.read_only);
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
        prop("StandardInputFileDescriptor", Value::Fd(Handle::Null)),
        // A probe that hangs is ended.
        prop("RuntimeMaxUSec", Value::U64(60_000_000)),
    ];
    properties.extend(sandbox(
        p.user,
        read_only_binds(&extra),
        p.writable.iter().map(|path| Bind::same(path)).collect(),
        tmp_size(p.memory_bytes),
    ));
    properties.extend(limits(p.cpu, p.memory_bytes, p.pids));
    properties.extend(match p.profile {
        ProbeProfile::Instance(network) => instance_network(host, network),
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
            build_env: Vec::new(),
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
            r_platform: "noble",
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
        // As the Hub's own procedure: R ignores the bundle's and the
        // user's start-up files, renv comes by its exact version, and the
        // host's site and user libraries are hidden.
        for command in commands {
            assert_eq!(command.argv[1..3], ["--vanilla", "-e"]);
        }
        assert!(commands[0].argv[3].contains("renv_\", wanted, \".tar.gz"));
        assert!(commands[0].argv[3].contains("/src/contrib/Archive/renv/"));
        assert!(!commands[0].argv[3].contains("install.packages(\"renv\""));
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
        assert!(commands[0].argv[3].contains(r#"\"); system(\"id"#));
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
                writable: &[Path::new("/var/lib/openseat/probes/abc/a")],
                read_only: &[Path::new("/var/lib/openseat/probes/abc/ro")],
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
                    "probe-inside".into(),
                    "first".into(),
                    "uid=61400".into(),
                ],
                flags: vec!["no-env-expand".into()],
            }]))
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
