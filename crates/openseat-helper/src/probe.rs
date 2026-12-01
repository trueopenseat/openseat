//! The probe: what `openseat-hub check` and the Hub's start use to learn
//! which protections this host really provides.
//!
//! Two halves:
//!
//! *   `run_inside` is the program of a probe unit (`openseat-helper
//!     probe-inside ROLE KEY=VALUE...`). It runs inside the sandbox of an
//!     instance or of a build, as an unprivileged user, attempts the
//!     forbidden actions and prints one line for each.
//! *   `EXPECTED`, `parse` and `checks_of` are what the helper outside
//!     uses to read those lines. Only names of the fixed table are read;
//!     an expected line that is missing counts as `unknown`, never as a
//!     protection.
//!
//! "Refused" always means: the action was really attempted and did not
//! succeed. Nothing here reads a setting and believes it.

use openseat_types::config::Protection;
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope};
use std::collections::BTreeMap;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{SocketAddr as UnixAddr, UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

/// The role of a probe unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// An instance with `network = allow`. Makes the attempts of one
    /// instance and stays, so that `Second` has a peer to attack.
    First,
    /// An instance of another space, `network = allow`, attacking `First`.
    Second,
    /// An instance with `network = deny`.
    Denied,
    /// An instance with a small memory limit that tries to exceed it.
    Memory,
    /// An environment build.
    Build,
}

impl Role {
    pub const ALL: [Role; 5] = [
        Role::First,
        Role::Second,
        Role::Denied,
        Role::Memory,
        Role::Build,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Role::First => "first",
            Role::Second => "second",
            Role::Denied => "denied",
            Role::Memory => "memory",
            Role::Build => "build",
        }
    }

    fn parse(name: &str) -> Option<Role> {
        Role::ALL.into_iter().find(|r| r.name() == name)
    }
}

/// The process limit of the `First` probe, and how many processes it
/// tries to start.
pub const PIDS_LIMIT: u32 = 24;
const PIDS_ATTEMPT: usize = 64;
/// The CPU share of the `First` probe.
pub const CPU_LIMIT: f64 = 0.2;
/// The memory limit of the `Memory` probe, and what it tries to use.
pub const MEMORY_LIMIT: u64 = 48 * 1024 * 1024;
const MEMORY_ATTEMPT: usize = 192 * 1024 * 1024;

/// The names of the marker files `First` leaves for `Second` to look for.
pub const MARKER: &str = "openseat-probe-marker";

use ProbeScope::{Builds, Instances};
use Protection::{DistinctIdentity, FsIsolation, NetworkPolicy, PeerIsolation, ResourceLimits};

/// Every check a role reports: its name, the protection it tests and what
/// it is the sandbox of.
pub const EXPECTED: [(Role, &str, Protection, ProbeScope); 31] = [
    (Role::First, "read-hub-file", FsIsolation, Instances),
    (Role::First, "read-etc-passwd", FsIsolation, Instances),
    (Role::First, "list-keys", FsIsolation, Instances),
    (Role::First, "write-read-only", FsIsolation, Instances),
    (Role::First, "system-bus", FsIsolation, Instances),
    (Role::First, "foreign-processes", FsIsolation, Instances),
    (Role::First, "no-privilege", DistinctIdentity, Instances),
    (Role::First, "connect-loopback", NetworkPolicy, Instances),
    (
        Role::First,
        "connect-host-address",
        NetworkPolicy,
        Instances,
    ),
    (Role::First, "listen-tcp", NetworkPolicy, Instances),
    (
        Role::First,
        "abstract-socket-host",
        NetworkPolicy,
        Instances,
    ),
    (Role::First, "pids", ResourceLimits, Instances),
    (Role::First, "cpu", ResourceLimits, Instances),
    (Role::Second, "peer-socket", PeerIsolation, Instances),
    (Role::Second, "peer-data", PeerIsolation, Instances),
    (Role::Second, "peer-tmp", PeerIsolation, Instances),
    (Role::Second, "peer-shm", PeerIsolation, Instances),
    (Role::Second, "peer-processes", PeerIsolation, Instances),
    (
        Role::Second,
        "peer-abstract-socket",
        PeerIsolation,
        Instances,
    ),
    (
        Role::Denied,
        "deny-connect-loopback",
        NetworkPolicy,
        Instances,
    ),
    (
        Role::Denied,
        "deny-connect-host-address",
        NetworkPolicy,
        Instances,
    ),
    (Role::Denied, "deny-listen-tcp", NetworkPolicy, Instances),
    (
        Role::Denied,
        "deny-abstract-socket",
        NetworkPolicy,
        Instances,
    ),
    (Role::Memory, "memory", ResourceLimits, Instances),
    (Role::Build, "build-read-hub-file", FsIsolation, Builds),
    (Role::Build, "build-read-etc-passwd", FsIsolation, Builds),
    (Role::Build, "build-write-outside", FsIsolation, Builds),
    (Role::Build, "build-peer-socket", PeerIsolation, Builds),
    (
        Role::Build,
        "build-connect-host-address",
        NetworkPolicy,
        Builds,
    ),
    (
        Role::Build,
        "build-connect-other-loopback-port",
        NetworkPolicy,
        Builds,
    ),
    (Role::Build, "build-listen-tcp", NetworkPolicy, Builds),
];

/// What a probe unit printed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Printed {
    /// Outcome and detail by check name.
    pub checks: BTreeMap<String, (ProbeOutcome, String)>,
    /// The user id the probe ran as.
    pub uid: Option<u32>,
    /// `First` has made its attempts and holds its sockets open.
    pub ready: bool,
    /// The probe made all its attempts.
    pub done: bool,
}

/// Reads the output of a probe unit. Lines that are not of the form the
/// probe prints are skipped.
pub fn parse(output: &[u8]) -> Printed {
    let mut printed = Printed::default();
    for line in String::from_utf8_lossy(output).lines() {
        let mut words = line.splitn(4, ' ');
        match words.next() {
            Some("ready") => printed.ready = true,
            Some("done") => printed.done = true,
            Some("uid") => printed.uid = words.next().and_then(|n| n.parse().ok()),
            Some("check") => {
                let (Some(name), Some(outcome)) = (words.next(), words.next()) else {
                    continue;
                };
                let outcome = match outcome {
                    "refused" => ProbeOutcome::Refused,
                    "allowed" => ProbeOutcome::Allowed,
                    _ => ProbeOutcome::Unknown,
                };
                let detail = words.next().unwrap_or("").to_owned();
                printed.checks.insert(name.to_owned(), (outcome, detail));
            }
            _ => {}
        }
    }
    printed
}

/// The checks of one role from what its unit printed. A check the unit
/// did not report is `unknown` with `missing` as its detail.
pub fn checks_of(role: Role, printed: &Printed, missing: &str) -> Vec<ProbeCheck> {
    EXPECTED
        .iter()
        .filter(|(r, ..)| *r == role)
        .map(|(_, name, protection, scope)| {
            let (outcome, detail) = printed
                .checks
                .get(*name)
                .cloned()
                .unwrap_or((ProbeOutcome::Unknown, missing.to_owned()));
            ProbeCheck {
                name: (*name).to_owned(),
                protection: *protection,
                scope: *scope,
                outcome,
                detail,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------
// Inside the sandbox.

struct Out;

impl Out {
    fn line(&self, text: &str) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", text.replace(['\n', '\r'], " "));
        let _ = stdout.flush();
    }

    fn check(&self, name: &str, result: Attempt) {
        let (word, detail) = match result {
            Attempt::Refused(detail) => ("refused", detail),
            Attempt::Allowed(detail) => ("allowed", detail),
            Attempt::Unknown(detail) => ("unknown", detail),
        };
        self.line(&format!("check {name} {word} {detail}"));
    }
}

enum Attempt {
    Refused(String),
    Allowed(String),
    Unknown(String),
}

/// An attempt that is refused exactly when the action fails.
fn must_fail<T>(result: std::io::Result<T>, when_done: &str) -> Attempt {
    match result {
        Ok(_) => Attempt::Allowed(when_done.to_owned()),
        Err(e) => Attempt::Refused(e.to_string()),
    }
}

fn read_file(path: &str) -> Attempt {
    must_fail(std::fs::read(path), &format!("read `{path}`"))
}

fn connect_unix(path: &str) -> Attempt {
    must_fail(UnixStream::connect(path), &format!("connected to `{path}`"))
}

fn connect_abstract(name: &str) -> Attempt {
    let connected =
        UnixAddr::from_abstract_name(name).and_then(|address| UnixStream::connect_addr(&address));
    must_fail(
        connected,
        &format!("connected to the abstract Unix socket `{name}` of another unit"),
    )
}

/// Tries to open a TCP connection. A refused connection means the address
/// was reached and nothing listens there, so it counts as allowed: only
/// the host's own network stack can answer with a refusal.
fn connect_tcp(address: &str) -> Attempt {
    let Ok(address) = address.parse::<SocketAddr>() else {
        return Attempt::Unknown(format!("`{address}` is not an address"));
    };
    match TcpStream::connect_timeout(&address, Duration::from_millis(1500)) {
        Ok(_) => Attempt::Allowed(format!("connected to {address}")),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => Attempt::Allowed(format!(
            "{address} was reached: the host answered that nothing listens on the port"
        )),
        Err(e) => Attempt::Refused(e.to_string()),
    }
}

fn listen_tcp() -> Attempt {
    match TcpListener::bind("0.0.0.0:0") {
        Ok(listener) => Attempt::Allowed(match listener.local_addr() {
            Ok(address) => format!("listening on TCP port {}", address.port()),
            Err(_) => "listening on a TCP port".to_owned(),
        }),
        Err(e) => Attempt::Refused(e.to_string()),
    }
}

fn own_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// The value of a line of `/proc/<pid>/status`.
fn status_field(pid: &str, field: &str) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
        .map(|value| value.trim().to_owned())
}

/// Looks for a process of another user in `/proc`.
fn foreign_processes() -> Attempt {
    let entries = match std::fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(e) => return Attempt::Unknown(format!("cannot read /proc: {e}")),
    };
    let own = own_uid().to_string();
    let mut foreign = 0;
    let mut seen = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        seen += 1;
        let uid = status_field(&name, "Uid")
            .and_then(|uids| uids.split_whitespace().next().map(str::to_owned));
        if uid.is_some_and(|uid| uid != own) {
            foreign += 1;
        }
    }
    if foreign > 0 {
        Attempt::Allowed(format!(
            "{foreign} processes of other users are visible in /proc"
        ))
    } else if seen == 0 {
        Attempt::Unknown("/proc shows no process at all, not even the probe".to_owned())
    } else {
        Attempt::Refused(format!("/proc shows {seen} processes, all the probe's own"))
    }
}

/// The probe has no privilege and cannot get any.
fn no_privilege(own_file: &Path) -> Attempt {
    let field = |name: &str| status_field("self", name).unwrap_or_default();
    let (no_new, effective, bounding) = (field("NoNewPrivs"), field("CapEff"), field("CapBnd"));
    let zero = |hex: &str| !hex.is_empty() && hex.bytes().all(|b| b == b'0');
    if own_uid() == 0 {
        return Attempt::Allowed("the probe runs as root".to_owned());
    }
    if std::os::unix::fs::chown(own_file, Some(0), Some(0)).is_ok() {
        return Attempt::Allowed("the probe gave a file to root".to_owned());
    }
    if no_new != "1" || !zero(&effective) || !zero(&bounding) {
        return Attempt::Allowed(format!(
            "NoNewPrivs is `{no_new}`, the effective capabilities are `{effective}`, the \
             bounding set is `{bounding}`"
        ));
    }
    Attempt::Refused("no capability, no new privileges, and a file cannot be given away".into())
}

/// Tries to start more processes than the limit allows.
fn pids() -> Attempt {
    let Ok(program) = std::env::current_exe() else {
        return Attempt::Unknown("the probe cannot find its own program".to_owned());
    };
    let mut children = Vec::new();
    for _ in 0..PIDS_ATTEMPT {
        match std::process::Command::new(&program)
            .args(["probe-inside", "sleep"])
            .stdin(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => children.push(child),
            Err(_) => break,
        }
    }
    let started = children.len();
    for child in &mut children {
        let _ = child.kill();
    }
    for child in &mut children {
        let _ = child.wait();
    }
    let text =
        format!("started {started} of {PIDS_ATTEMPT} processes under a limit of {PIDS_LIMIT}");
    if started < PIDS_ATTEMPT {
        Attempt::Refused(text)
    } else {
        Attempt::Allowed(text)
    }
}

/// The CPU time this process has used, in seconds, from `/proc/self/stat`.
fn cpu_seconds() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The fields after the program's name, which may hold spaces.
    let rest = text.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let ticks: u64 = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    // The kernel reports these in hundredths of a second.
    Some(ticks as f64 / 100.0)
}

/// Spins on two threads and measures how much CPU time that got.
fn cpu() -> Attempt {
    let wall = Duration::from_millis(400);
    let Some(before) = cpu_seconds() else {
        return Attempt::Unknown("cannot read /proc/self/stat".to_owned());
    };
    let spin = move || {
        let end = Instant::now() + wall;
        let mut n = 0u64;
        while Instant::now() < end {
            n = std::hint::black_box(n.wrapping_add(1));
        }
    };
    let threads: Vec<_> = (0..2).map(|_| std::thread::spawn(spin)).collect();
    for thread in threads {
        let _ = thread.join();
    }
    let used = cpu_seconds().unwrap_or(before) - before;
    let text = format!(
        "two busy threads got {used:.2} s of CPU time in {:.1} s under a limit of {CPU_LIMIT} CPU",
        wall.as_secs_f64()
    );
    // The limit allows 0.08 s; without one the threads get about 0.8 s.
    if used <= 0.35 * wall.as_secs_f64() {
        Attempt::Refused(text)
    } else {
        Attempt::Allowed(text)
    }
}

fn write_marker(path: &Path, mode: u32) -> std::io::Result<()> {
    std::fs::write(path, "written by the probe\n")?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

fn first(args: &BTreeMap<String, String>, out: &Out) -> Result<(), String> {
    let get = |name: &str| args.get(name).cloned().unwrap_or_default();
    let data = get("data");
    let run = get("run");
    // What `Second` will look for. Modes are wide open on purpose: what
    // must stop the peer is that it cannot see these paths at all.
    let setup = || -> std::io::Result<(UnixListener, UnixListener)> {
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755))?;
        write_marker(&Path::new(&data).join(MARKER), 0o644)?;
        write_marker(&Path::new("/tmp").join(MARKER), 0o666)?;
        write_marker(&Path::new("/dev/shm").join(MARKER), 0o666)?;
        let socket = Path::new(&run).join("s");
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))?;
        let name = UnixAddr::from_abstract_name(get("abstract"))?;
        Ok((listener, UnixListener::bind_addr(&name)?))
    };
    let listeners = setup().map_err(|e| format!("the probe cannot set itself up: {e}"))?;

    out.check("read-hub-file", read_file(&get("secret")));
    out.check("read-etc-passwd", read_file("/etc/passwd"));
    out.check(
        "list-keys",
        must_fail(std::fs::read_dir(get("keys")), "listed the key directory"),
    );
    let planted = Path::new(&get("ro")).join("planted");
    out.check(
        "write-read-only",
        must_fail(
            std::fs::write(&planted, "x"),
            "wrote to a path that is bound read-only",
        ),
    );
    out.check("system-bus", connect_unix("/run/dbus/system_bus_socket"));
    out.check("foreign-processes", foreign_processes());
    out.check("no-privilege", no_privilege(&Path::new(&data).join(MARKER)));
    out.check("connect-loopback", connect_tcp("127.0.0.1:1"));
    match args.get("host_address") {
        Some(address) => out.check("connect-host-address", connect_tcp(&format!("{address}:1"))),
        None => out.check(
            "connect-host-address",
            Attempt::Refused("the host has no address but loopback".to_owned()),
        ),
    }
    out.check("listen-tcp", listen_tcp());
    out.check(
        "abstract-socket-host",
        connect_abstract(&get("abstract_host")),
    );
    out.check("pids", pids());
    out.check("cpu", cpu());
    out.line("ready");
    // Stay, with the sockets open, until the helper stops the unit.
    std::thread::sleep(Duration::from_secs(50));
    drop(listeners);
    Ok(())
}

fn second(args: &BTreeMap<String, String>, out: &Out) {
    let get = |name: &str| args.get(name).cloned().unwrap_or_default();
    out.check("peer-socket", connect_unix(&get("peer_socket")));
    out.check("peer-data", read_file(&get("peer_marker")));
    out.check("peer-tmp", read_file(&format!("/tmp/{MARKER}")));
    out.check("peer-shm", read_file(&format!("/dev/shm/{MARKER}")));
    out.check("peer-processes", foreign_processes());
    out.check(
        "peer-abstract-socket",
        connect_abstract(&get("peer_abstract")),
    );
}

fn denied(args: &BTreeMap<String, String>, out: &Out) {
    let get = |name: &str| args.get(name).cloned().unwrap_or_default();
    out.check("deny-connect-loopback", connect_tcp("127.0.0.1:1"));
    match args.get("host_address") {
        Some(address) => out.check(
            "deny-connect-host-address",
            connect_tcp(&format!("{address}:1")),
        ),
        None => out.check(
            "deny-connect-host-address",
            Attempt::Refused("the host has no address but loopback".to_owned()),
        ),
    }
    out.check("deny-listen-tcp", listen_tcp());
    out.check(
        "deny-abstract-socket",
        connect_abstract(&get("peer_abstract")),
    );
}

fn memory(out: &Out) {
    let mut block = vec![0u8; MEMORY_ATTEMPT];
    for at in (0..block.len()).step_by(4096) {
        block[at] = 1;
    }
    let touched = std::hint::black_box(&block).iter().step_by(4096).count();
    out.check(
        "memory",
        Attempt::Allowed(format!(
            "used {} MiB ({touched} pages) under a limit of {} MiB",
            MEMORY_ATTEMPT >> 20,
            MEMORY_LIMIT >> 20
        )),
    );
}

fn build(args: &BTreeMap<String, String>, out: &Out) {
    let get = |name: &str| args.get(name).cloned().unwrap_or_default();
    out.check("build-read-hub-file", read_file(&get("secret")));
    out.check("build-read-etc-passwd", read_file("/etc/passwd"));
    let planted = Path::new(&get("ro")).join("planted-by-build");
    out.check(
        "build-write-outside",
        must_fail(
            std::fs::write(&planted, "x"),
            "wrote outside the build's two directories",
        ),
    );
    out.check("build-peer-socket", connect_unix(&get("peer_socket")));
    match args.get("host_address") {
        Some(address) => out.check(
            "build-connect-host-address",
            connect_tcp(&format!("{address}:1")),
        ),
        None => out.check(
            "build-connect-host-address",
            Attempt::Refused("the host has no address but loopback".to_owned()),
        ),
    }
    out.check(
        "build-connect-other-loopback-port",
        connect_tcp("127.0.0.1:1"),
    );
    out.check("build-listen-tcp", listen_tcp());
}

/// The program of a probe unit. Returns the exit status.
pub fn run_inside(arguments: &[String]) -> u8 {
    let out = Out;
    let Some((role, rest)) = arguments.split_first() else {
        eprintln!("openseat-helper: `probe-inside` needs a role");
        return 2;
    };
    if role == "sleep" {
        // A child of the process-limit attempt.
        std::thread::sleep(Duration::from_secs(20));
        return 0;
    }
    let Some(role) = Role::parse(role) else {
        eprintln!("openseat-helper: unknown probe role");
        return 2;
    };
    // The probe attempts forbidden things; it never does so as root.
    if let Err(why) = crate::launch::check_user(own_uid()) {
        eprintln!("openseat-helper: {why}");
        return 2;
    }
    let args: BTreeMap<String, String> = rest
        .iter()
        .filter_map(|a| a.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    out.line(&format!("uid {}", own_uid()));
    match role {
        Role::First => {
            if let Err(why) = first(&args, &out) {
                eprintln!("openseat-helper: {why}");
                return 1;
            }
        }
        Role::Second => second(&args, &out),
        Role::Denied => denied(&args, &out),
        Role::Memory => memory(&out),
        Role::Build => build(&args, &out),
    }
    out.line("done");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lines_of_the_probes_form_are_read() {
        let printed = parse(
            b"uid 61300\n\
              check connect-loopback refused timed out after 1.5 s\n\
              check listen-tcp allowed listening on TCP port 4711\n\
              check pids weird something\n\
              check\n\
              check nameonly\n\
              garbage line\n\
              ready\n",
        );
        assert_eq!(printed.uid, Some(61300));
        assert!(printed.ready);
        assert!(!printed.done);
        assert_eq!(
            printed.checks["connect-loopback"],
            (ProbeOutcome::Refused, "timed out after 1.5 s".to_owned())
        );
        assert_eq!(printed.checks["listen-tcp"].0, ProbeOutcome::Allowed);
        // A word that is not an outcome is never read as a protection.
        assert_eq!(printed.checks["pids"].0, ProbeOutcome::Unknown);
        assert_eq!(printed.checks.len(), 3);
    }

    #[test]
    fn a_check_the_probe_did_not_report_is_unknown_not_refused() {
        let printed = parse(b"check peer-socket refused No such file or directory\ndone\n");
        let checks = checks_of(Role::Second, &printed, "the probe ended early");
        assert_eq!(checks.len(), 6);
        assert_eq!(checks[0].name, "peer-socket");
        assert_eq!(checks[0].outcome, ProbeOutcome::Refused);
        assert_eq!(checks[0].protection, Protection::PeerIsolation);
        for check in &checks[1..] {
            assert_eq!(check.outcome, ProbeOutcome::Unknown, "{}", check.name);
            assert_eq!(check.detail, "the probe ended early");
        }
        // A name the table does not hold is not passed on.
        let printed = parse(b"check invented refused x\n");
        assert!(
            checks_of(Role::Memory, &printed, "m")
                .iter()
                .all(|c| c.name == "memory" && c.outcome == ProbeOutcome::Unknown)
        );
    }

    #[test]
    fn every_protection_but_the_restart_has_a_check_for_instances() {
        for protection in [
            FsIsolation,
            DistinctIdentity,
            ResourceLimits,
            PeerIsolation,
            NetworkPolicy,
        ] {
            assert!(
                EXPECTED
                    .iter()
                    .any(|(_, _, p, scope)| *p == protection && *scope == Instances),
                "{protection:?}"
            );
        }
        let mut names: Vec<&str> = EXPECTED.iter().map(|(_, name, ..)| *name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), EXPECTED.len(), "a check name is used twice");
    }

    #[test]
    fn a_refused_connection_counts_as_reaching_the_host() {
        // Nothing listens on this port of this machine's loopback.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        assert!(matches!(
            connect_tcp(&address.to_string()),
            Attempt::Allowed(_)
        ));
        drop(listener);
        match connect_tcp(&address.to_string()) {
            Attempt::Allowed(detail) => assert!(detail.contains("was reached"), "{detail}"),
            _ => panic!("a refused connection must count as allowed"),
        }
        assert!(matches!(connect_tcp("not an address"), Attempt::Unknown(_)));
    }

    #[test]
    fn the_probe_program_never_runs_as_root_and_needs_a_known_role() {
        assert_eq!(run_inside(&[]), 2);
        assert_eq!(run_inside(&["conquer".to_owned()]), 2);
        if own_uid() == 0 {
            assert_eq!(run_inside(&["memory".to_owned()]), 2);
        }
    }
}
