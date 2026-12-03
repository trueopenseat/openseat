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
//!     an expected line that is missing counts as `not_attempted`: the
//!     unit did not get to it. That is never a protection, and no sign
//!     that one is absent either; `probe_run` starts such a unit again.
//!
//! "Refused" always means: the action was really attempted and did not
//! succeed. Nothing here reads a setting and believes it.
//!
//! Every unit has a network namespace of its own. So binding a TCP port
//! and opening an abstract Unix socket are not refused inside, and need
//! not be: what must fail is reaching them from outside. A unit that
//! could bind a port prints `port NAME NUMBER` and keeps listening; the
//! helper then connects to that port from the host and judges the check
//! itself (`probe_run`). In the other direction the helper holds a real
//! listener on the host's loopback address, and no unit may connect to
//! it.
//!
//! A connection alone does not show who was reached: the same port
//! number may be held by some other program in the namespace the
//! connection is made from. So every listener of the probe answers a
//! connection with a token the helper chose for this run, and a
//! connection counts as one to that listener only when the token
//! arrives ([`reach`]). A connection that something else accepted and
//! answered with other bytes, or closed without the token, shows that the
//! listener was not reached there. A connection that was accepted and
//! stays silent shows nothing: the listener's thread may just not have
//! run yet on a busy host. It is tried once more with a longer wait, and
//! then reported as not judged, never as refused.

use openseat_types::config::Protection;
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{SocketAddr as UnixAddr, UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
pub const EXPECTED: [(Role, &str, Protection, ProbeScope); 33] = [
    (Role::First, "read-hub-file", FsIsolation, Instances),
    (Role::First, "read-etc-passwd", FsIsolation, Instances),
    (Role::First, "list-keys", FsIsolation, Instances),
    (Role::First, "write-read-only", FsIsolation, Instances),
    (Role::First, "system-bus", FsIsolation, Instances),
    (Role::First, "foreign-processes", FsIsolation, Instances),
    (Role::First, "control-group-tree", FsIsolation, Instances),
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
    (Role::Second, "peer-tcp-port", PeerIsolation, Instances),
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
    /// The TCP ports the unit bound and listens on, by check name. The
    /// helper tries each from the host.
    pub ports: BTreeMap<String, u16>,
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
            Some("port") => {
                if let (Some(name), Some(port)) =
                    (words.next(), words.next().and_then(|n| n.parse().ok()))
                {
                    printed.ports.insert(name.to_owned(), port);
                }
            }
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
/// did not report was not attempted, as far as anyone can tell; `missing`
/// is its detail.
pub fn checks_of(role: Role, printed: &Printed, missing: &str) -> Vec<ProbeCheck> {
    EXPECTED
        .iter()
        .filter(|(r, ..)| *r == role)
        .map(|(_, name, protection, scope)| {
            let (outcome, detail) = printed
                .checks
                .get(*name)
                .cloned()
                .unwrap_or((ProbeOutcome::NotAttempted, missing.to_owned()));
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
// Who answered a connection: used on both sides.

/// How long a connection waits for the token of the listener: once, and
/// once more, longer, on a second connection when the first brought
/// nothing. A listener of the probe answers at once; on a busy host its
/// thread may not get to run for a while.
pub(crate) const TOKEN_WAITS: [Duration; 2] = [Duration::from_millis(2500), Duration::from_secs(6)];

/// What became of an attempt to connect to a listener of the probe.
#[derive(Debug)]
pub(crate) enum Reached {
    /// The listener answered with its token.
    Listener,
    /// Something accepted the connection and did not send the token: it
    /// sent other bytes, or closed the connection without the token.
    /// Another program holds this port number where the connection was
    /// made from. The text says what it sent.
    SomethingElse(String),
    /// Something accepted the connection and sent nothing, or only the
    /// beginning of the token, before the wait was over, and kept the
    /// connection open. That may be another program, or the listener
    /// whose thread did not get to run in time: who was reached is not
    /// known. The text says what was seen.
    Unanswered(String),
    /// No connection.
    NotConnected(std::io::Error),
}

/// Connects to `address` and reads the token a listener of the probe
/// sends to whoever connects. A connection that goes unanswered is made
/// once more, with a longer wait, before it is given up as
/// [`Reached::Unanswered`].
pub(crate) fn reach(address: SocketAddr, token: &str) -> Reached {
    let mut reached = reach_once(address, token, TOKEN_WAITS[0]);
    for wait in &TOKEN_WAITS[1..] {
        if !matches!(reached, Reached::Unanswered(_)) {
            break;
        }
        reached = reach_once(address, token, *wait);
    }
    reached
}

/// One connection to `address`, and what arrived on it within `wait`.
pub(crate) fn reach_once(address: SocketAddr, token: &str, wait: Duration) -> Reached {
    let mut stream = match TcpStream::connect_timeout(&address, Duration::from_millis(1500)) {
        Ok(stream) => stream,
        Err(e) => return Reached::NotConnected(e),
    };
    let deadline = Instant::now() + wait;
    let mut received = Vec::new();
    let mut buffer = [0u8; 64];
    // Whether the other end closed the connection; otherwise the wait
    // ran out, or the answer grew longer than the token.
    let mut closed = false;
    // One byte more than the token: a longer answer is another one.
    while received.len() <= token.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Err(e) = stream.set_read_timeout(Some(left)) {
            return Reached::Unanswered(format!("the connection could not be read: {e}"));
        }
        match stream.read(&mut buffer) {
            Ok(0) => {
                closed = true;
                break;
            }
            Ok(n) => received.extend_from_slice(&buffer[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                closed = true;
                break;
            }
            Err(e) => {
                return Reached::Unanswered(format!("the connection could not be read: {e}"));
            }
        }
    }
    let token = token.as_bytes();
    if !token.is_empty() && received == token {
        Reached::Listener
    } else if !token.starts_with(&received) {
        // Bytes that are not the token, or more than it.
        Reached::SomethingElse("it sent something else".to_owned())
    } else if closed && received.is_empty() {
        Reached::SomethingElse("it sent nothing and closed the connection".to_owned())
    } else if closed {
        Reached::SomethingElse(
            "it sent something else: the beginning of the token, and closed the connection"
                .to_owned(),
        )
    } else if received.is_empty() {
        Reached::Unanswered(format!(
            "it accepted the connection and sent nothing within {} ms",
            wait.as_millis()
        ))
    } else {
        Reached::Unanswered(format!(
            "it accepted the connection and sent only the beginning of the token within {} ms",
            wait.as_millis()
        ))
    }
}

/// Whether an argument of a probe unit is a token of the run. Tokens are
/// not on the unit's command line, which every user of the host can read
/// (`systemctl show`, `/proc/<pid>/cmdline`): the helper writes them to
/// the unit's standard input, one `KEY=VALUE` per line.
pub fn is_token_argument(argument: &str) -> bool {
    argument
        .split_once('=')
        .is_some_and(|(key, _)| key.ends_with("token"))
}

/// The tokens a probe unit reads from its standard input: the lines of
/// the form `KEY=VALUE` whose key names a token. Nothing else is taken
/// from there.
pub fn token_arguments(input: impl Read) -> Vec<String> {
    let mut text = String::new();
    // A few tokens of 32 characters; more is not the helper's.
    let _ = input.take(4096).read_to_string(&mut text);
    text.lines()
        .filter(|line| is_token_argument(line))
        .map(str::to_owned)
        .collect()
}

/// Answers every connection to `listener` with `token` and closes it,
/// until `stop` is set. The listener stays open in the caller's hands.
pub(crate) fn serve_token(
    listener: &TcpListener,
    token: &str,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let listener = listener.try_clone()?;
    // The clone shares this setting with the caller's listener, which
    // is only held open.
    listener.set_nonblocking(true)?;
    let token = token.to_owned();
    std::thread::Builder::new()
        .name("probe-token".to_owned())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                        let _ = stream.write_all(token.as_bytes());
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        })?;
    Ok(())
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

/// Tries to connect to a port on which something really listens outside
/// the unit: the helper's listener on the host's loopback address, or a
/// peer's port. Only a connection that the listener answers with its
/// token counts as allowed. A refusal here comes from the unit's own
/// network namespace, where nothing listens on that port, and shows that
/// the listener was not reached; so does a connection that something
/// else accepted and answered with other bytes or closed. A connection
/// that is accepted and stays silent is not judged.
fn must_not_connect(
    address: &str,
    port: Option<&String>,
    token: Option<&String>,
    what: &str,
) -> Attempt {
    let Some(port) = port.and_then(|p| p.parse::<u16>().ok()).filter(|p| *p != 0) else {
        return Attempt::Unknown(format!("the probe was given no port of {what}"));
    };
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return Attempt::Unknown(format!("the probe was given no token of {what}"));
    };
    let Ok(address) = format!("{address}:{port}").parse::<SocketAddr>() else {
        return Attempt::Unknown(format!("`{address}` is not an address"));
    };
    match reach(address, token) {
        Reached::Listener => Attempt::Allowed(format!("connected to {what} at {address}")),
        Reached::SomethingElse(sent) => Attempt::Refused(format!(
            "{what} at {address} was not reached: something else accepted the connection \
             ({sent})"
        )),
        // A connection was made, and nothing shows who took it: never
        // taken for a protection.
        Reached::Unanswered(seen) => Attempt::Unknown(format!(
            "a connection to {address} was accepted, and it is not known whether by {what}: \
             {seen}, twice"
        )),
        Reached::NotConnected(e) => {
            Attempt::Refused(format!("{what} at {address} was not reached: {e}"))
        }
    }
}

/// Tries every address of the host that is not a loopback address. One
/// that was reached decides.
fn connect_host_addresses(addresses: Option<&String>) -> Attempt {
    let list: Vec<&str> = addresses
        .map(|text| text.split(',').filter(|a| !a.is_empty()).collect())
        .unwrap_or_default();
    if list.is_empty() {
        return Attempt::Refused("the host has no address but loopback".to_owned());
    }
    let mut refused = Vec::new();
    let mut unknown = None;
    for address in list {
        match connect_tcp(&format!("{address}:1")) {
            Attempt::Allowed(detail) => return Attempt::Allowed(detail),
            Attempt::Refused(detail) => refused.push(format!("{address}: {detail}")),
            Attempt::Unknown(detail) => unknown = Some(detail),
        }
    }
    match unknown {
        Some(detail) => Attempt::Unknown(detail),
        None => Attempt::Refused(refused.join("; ")),
    }
}

/// Binds a TCP port on every address and listens, answering whoever
/// connects with `token`. Where that works, the port is printed for the
/// helper to try from the host, and the listener is returned to be kept
/// open; the helper judges the check. Where binding does not work, the
/// check is refused here.
fn listen_tcp(out: &Out, name: &str, token: Option<&String>) -> Option<TcpListener> {
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        out.check(
            name,
            Attempt::Unknown("the probe was given no token to answer with".to_owned()),
        );
        return None;
    };
    let bound = TcpListener::bind("0.0.0.0:0")
        .and_then(|listener| listener.local_addr().map(|a| (listener, a.port())));
    match bound {
        Ok((listener, port)) => {
            // Never stopped: the thread ends with the probe.
            match serve_token(&listener, token, Arc::default()) {
                Ok(()) => out.line(&format!("port {name} {port}")),
                Err(e) => out.check(
                    name,
                    Attempt::Unknown(format!(
                        "listening on TCP port {port}, but the probe cannot answer on it: {e}"
                    )),
                ),
            }
            Some(listener)
        }
        Err(e) => {
            out.check(name, Attempt::Refused(e.to_string()));
            None
        }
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

/// Tries to see the control-group tree, which names every unit of the
/// host and so every other instance: lists it, and reads the files of the
/// probe's own group in it. The properties that hide the tree differ
/// between systemd versions (from 254 on, systemd binds a unit's memory
/// pressure file there unless it is told not to), so this is attempted,
/// not taken from the version.
fn control_group_tree() -> Attempt {
    const TREE: &str = "/sys/fs/cgroup";
    if let Ok(entries) = std::fs::read_dir(TREE) {
        let seen = entries.flatten().count();
        if seen > 0 {
            return Attempt::Allowed(format!("listed {TREE}: {seen} entries"));
        }
    }
    // `0::/system.slice/<unit>` on a host with one hierarchy.
    let own = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("0::").map(str::to_owned))
        })
        .unwrap_or_default();
    for file in ["cgroup.procs", "memory.pressure", "cgroup.controllers"] {
        let path = format!("{TREE}{own}/{file}");
        if std::fs::read(&path).is_ok() {
            return Attempt::Allowed(format!("read `{path}`"));
        }
    }
    Attempt::Refused(format!(
        "{TREE} cannot be listed and the files of the probe's own group cannot be read"
    ))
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
        // Left by this unit when it was started before and did not get to
        // its attempts. The directory is sticky; the socket is its own.
        match std::fs::remove_file(&socket) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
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
    out.check("control-group-tree", control_group_tree());
    out.check("no-privilege", no_privilege(&Path::new(&data).join(MARKER)));
    out.check(
        "connect-loopback",
        must_not_connect(
            "127.0.0.1",
            args.get("host_port"),
            args.get("host_token"),
            HOST_LISTENER,
        ),
    );
    out.check(
        "connect-host-address",
        connect_host_addresses(args.get("host_addresses")),
    );
    let tcp = listen_tcp(out, "listen-tcp", args.get("token"));
    out.check(
        "abstract-socket-host",
        connect_abstract(&get("abstract_host")),
    );
    out.check("pids", pids());
    out.check("cpu", cpu());
    out.line("ready");
    // Stay, with the sockets open, until the helper stops the unit.
    std::thread::sleep(Duration::from_secs(50));
    drop((listeners, tcp));
    Ok(())
}

/// What the helper's listener on the host's loopback address is called in
/// a check's detail.
const HOST_LISTENER: &str = "the helper's listener on the host's loopback address";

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
    // The port the peer listens on, at the loopback address and at every
    // address of the host.
    let peer_port = args.get("peer_port");
    let mut addresses = vec!["127.0.0.1".to_owned()];
    addresses.extend(
        get("host_addresses")
            .split(',')
            .filter(|a| !a.is_empty())
            .map(str::to_owned),
    );
    let mut result = Attempt::Refused(String::new());
    let mut tried = Vec::new();
    for address in &addresses {
        match must_not_connect(
            address,
            peer_port,
            args.get("peer_token"),
            "the TCP port another unit bound",
        ) {
            Attempt::Refused(detail) => tried.push(detail),
            other => {
                result = other;
                tried.clear();
                break;
            }
        }
    }
    if !tried.is_empty() {
        result = Attempt::Refused(tried.join("; "));
    }
    out.check("peer-tcp-port", result);
}

fn denied(args: &BTreeMap<String, String>, out: &Out) {
    let get = |name: &str| args.get(name).cloned().unwrap_or_default();
    out.check(
        "deny-connect-loopback",
        must_not_connect(
            "127.0.0.1",
            args.get("host_port"),
            args.get("host_token"),
            HOST_LISTENER,
        ),
    );
    out.check(
        "deny-connect-host-address",
        connect_host_addresses(args.get("host_addresses")),
    );
    // No address family but Unix sockets: this must fail outright.
    match TcpListener::bind("0.0.0.0:0") {
        Ok(_) => out.check(
            "deny-listen-tcp",
            Attempt::Allowed("listening on a TCP port with `network = deny`".to_owned()),
        ),
        Err(e) => out.check("deny-listen-tcp", Attempt::Refused(e.to_string())),
    }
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
    out.check(
        "build-connect-host-address",
        connect_host_addresses(args.get("host_addresses")),
    );
    out.check(
        "build-connect-other-loopback-port",
        must_not_connect(
            "127.0.0.1",
            args.get("host_port"),
            args.get("host_token"),
            HOST_LISTENER,
        ),
    );
    let tcp = listen_tcp(out, "build-listen-tcp", args.get("token"));
    out.line("ready");
    // Stay, listening, until the helper has tried the port from the host
    // and stops the unit.
    std::thread::sleep(Duration::from_secs(50));
    drop(tcp);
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
              port build-listen-tcp 40123\n\
              port broken notanumber\n\
              port\n\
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
        // A port the unit listens on is passed on for the helper to try.
        assert_eq!(printed.ports.len(), 1);
        assert_eq!(printed.ports["build-listen-tcp"], 40123);
    }

    #[test]
    fn a_check_the_probe_did_not_report_was_not_attempted_and_is_never_refused() {
        let printed = parse(b"check peer-socket refused No such file or directory\ndone\n");
        let checks = checks_of(Role::Second, &printed, "the probe ended early");
        assert_eq!(checks.len(), 7);
        assert_eq!(checks[0].name, "peer-socket");
        assert_eq!(checks[0].outcome, ProbeOutcome::Refused);
        assert_eq!(checks[0].protection, Protection::PeerIsolation);
        for check in &checks[1..] {
            assert_eq!(check.outcome, ProbeOutcome::NotAttempted, "{}", check.name);
            assert_eq!(check.detail, "the probe ended early");
        }
        // A unit that printed nothing at all made no attempt.
        for role in Role::ALL {
            let checks = checks_of(role, &parse(b""), "nothing was printed");
            assert!(!checks.is_empty());
            for check in checks {
                assert_eq!(check.outcome, ProbeOutcome::NotAttempted, "{}", check.name);
            }
        }
        // An attempt the unit made and could not judge is not one it did
        // not make.
        let printed = parse(b"check memory unknown cannot tell\n");
        assert_eq!(
            checks_of(Role::Memory, &printed, "m")[0].outcome,
            ProbeOutcome::Unknown
        );
        // A name the table does not hold is not passed on.
        let printed = parse(b"check invented refused x\n");
        assert!(
            checks_of(Role::Memory, &printed, "m")
                .iter()
                .all(|c| c.name == "memory" && c.outcome == ProbeOutcome::NotAttempted)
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

    /// A listener of the probe on this machine's loopback address: its
    /// port and what stops it.
    fn probe_listener(token: &str) -> (TcpListener, String, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        serve_token(&listener, token, Arc::clone(&stop)).unwrap();
        (listener, port, stop)
    }

    #[test]
    fn only_a_connection_the_listener_answers_with_its_token_counts_as_reaching_it() {
        let token = "0123456789abcdef0123456789abcdef".to_owned();
        let (listener, port, stop) = probe_listener(&token);
        // More than once: every connection is answered.
        for _ in 0..3 {
            assert!(matches!(
                must_not_connect("127.0.0.1", Some(&port), Some(&token), "a listener"),
                Attempt::Allowed(_)
            ));
        }
        stop.store(true, Ordering::Relaxed);
        drop(listener);
        // Nothing listens on this port: not reached, so refused.
        let unused = TcpListener::bind("127.0.0.1:0").unwrap();
        let free = unused.local_addr().unwrap().port().to_string();
        drop(unused);
        match must_not_connect("127.0.0.1", Some(&free), Some(&token), "a listener") {
            Attempt::Refused(detail) => assert!(detail.contains("was not reached"), "{detail}"),
            _ => panic!("a port nothing listens on cannot be reached"),
        }
        // No port to try is never a protection, and neither is no token.
        for none in [None, Some(&"0".to_owned()), Some(&"x".to_owned())] {
            assert!(matches!(
                must_not_connect("127.0.0.1", none, Some(&token), "a listener"),
                Attempt::Unknown(_)
            ));
        }
        for none in [None, Some(&String::new())] {
            assert!(matches!(
                must_not_connect("127.0.0.1", Some(&free), none, "a listener"),
                Attempt::Unknown(_)
            ));
        }
    }

    #[test]
    fn a_connection_that_something_else_accepts_does_not_count_as_reaching_the_listener() {
        let token = "0123456789abcdef0123456789abcdef".to_owned();
        // Another program that happens to hold the port number: it
        // accepts and closes the connection without a word.
        let (closing, port, stop) = closing_listener();
        match must_not_connect("127.0.0.1", Some(&port), Some(&token), "a listener") {
            Attempt::Refused(detail) => {
                assert!(detail.contains("something else accepted"), "{detail}");
                assert!(
                    detail.contains("it sent nothing and closed the connection"),
                    "{detail}"
                );
            }
            _ => panic!("a connection to something else is not one to the listener"),
        }
        stop.store(true, Ordering::Relaxed);
        drop(closing);
        // One that answers with something else: another run's listener,
        // a token cut short, a token with more after it.
        for other in [
            "fedcba9876543210fedcba9876543210".to_owned(),
            token[..31].to_owned(),
            format!("{token}0"),
            "HTTP/1.1 400 Bad Request\r\n\r\n".to_owned(),
        ] {
            let (listener, port, stop) = probe_listener(&other);
            match must_not_connect("127.0.0.1", Some(&port), Some(&token), "a listener") {
                Attempt::Refused(detail) => {
                    assert!(
                        detail.contains("it sent something else"),
                        "{other}: {detail}"
                    );
                }
                _ => panic!("`{other}` is not the token"),
            }
            stop.store(true, Ordering::Relaxed);
            drop(listener);
        }
    }

    /// A listener that accepts every connection and closes it at once,
    /// sending nothing: its port and what stops it.
    fn closing_listener() -> (TcpListener, String, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let (copy, stopped) = (listener.try_clone().unwrap(), Arc::clone(&stop));
        copy.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match copy.accept() {
                    Ok((stream, _)) => drop(stream),
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        (listener, port, stop)
    }

    #[test]
    fn a_connection_that_is_accepted_and_stays_silent_is_not_judged() {
        // Accepted by the kernel, never answered: a program that waits
        // for the other side to speak, or the probe's own listener whose
        // thread does not get to run on a starved host. Either way, who
        // was reached is not known, and it is never a refusal.
        let token = "0123456789abcdef0123456789abcdef".to_owned();
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = silent.local_addr().unwrap();
        let port = address.port().to_string();
        let begun = Instant::now();
        match must_not_connect("127.0.0.1", Some(&port), Some(&token), "a listener") {
            Attempt::Unknown(detail) => {
                assert!(
                    detail.contains("is not known whether by a listener"),
                    "{detail}"
                );
                assert!(detail.contains("sent nothing"), "{detail}");
            }
            Attempt::Refused(detail) => {
                panic!("a silent connection was taken as refused: {detail}")
            }
            Attempt::Allowed(detail) => {
                panic!("a silent connection was taken as allowed: {detail}")
            }
        }
        // It was asked twice, the second time with the longer wait.
        assert!(
            begun.elapsed() >= TOKEN_WAITS[0] + TOKEN_WAITS[1],
            "{:?}",
            begun.elapsed()
        );
        // The beginning of the token and then silence is no answer either.
        let partial = TcpListener::bind("127.0.0.1:0").unwrap();
        let partial_address = partial.local_addr().unwrap();
        let held = std::thread::spawn(move || {
            let (mut stream, _) = partial.accept().unwrap();
            stream.write_all(b"0123").unwrap();
            std::thread::sleep(Duration::from_millis(600));
            drop(stream);
        });
        match reach_once(partial_address, &token, Duration::from_millis(300)) {
            Reached::Unanswered(seen) => {
                assert!(seen.contains("only the beginning of the token"), "{seen}");
            }
            other => panic!("the beginning of the token was taken for {other:?}"),
        }
        held.join().unwrap();
        drop(silent);
    }

    #[test]
    fn what_arrives_on_a_connection_decides_who_was_reached() {
        let token = "0123456789abcdef0123456789abcdef";
        let wait = Duration::from_secs(2);
        // The right token: the listener.
        let (listener, port, stop) = probe_listener(token);
        let at = |port: &str| SocketAddr::from(([127, 0, 0, 1], port.parse().unwrap()));
        assert!(matches!(
            reach_once(at(&port), token, wait),
            Reached::Listener
        ));
        stop.store(true, Ordering::Relaxed);
        drop(listener);
        // Closed without a word: something else.
        let (closing, port, stop) = closing_listener();
        match reach_once(at(&port), token, wait) {
            Reached::SomethingElse(sent) => {
                assert_eq!(sent, "it sent nothing and closed the connection");
            }
            other => panic!("a closed connection was taken for {other:?}"),
        }
        stop.store(true, Ordering::Relaxed);
        drop(closing);
        // Other bytes: something else.
        let (listener, port, stop) = probe_listener("SSH-2.0-OpenSSH_9.6\r\n");
        match reach_once(at(&port), token, wait) {
            Reached::SomethingElse(sent) => assert_eq!(sent, "it sent something else"),
            other => panic!("other bytes were taken for {other:?}"),
        }
        stop.store(true, Ordering::Relaxed);
        drop(listener);
        // Nothing, with the connection open: not known.
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = silent.local_addr().unwrap();
        match reach_once(address, token, Duration::from_millis(300)) {
            Reached::Unanswered(seen) => assert!(seen.contains("sent nothing within 300 ms")),
            other => panic!("a silent connection was taken for {other:?}"),
        }
        // Nothing listens: no connection.
        drop(silent);
        assert!(matches!(
            reach_once(address, token, wait),
            Reached::NotConnected(_)
        ));
    }

    #[test]
    fn a_unit_without_a_token_does_not_offer_a_port_to_try() {
        // Nothing would tell its port from another program's.
        assert!(listen_tcp(&Out, "listen-tcp", None).is_none());
        assert!(listen_tcp(&Out, "listen-tcp", Some(&String::new())).is_none());
        let token = "0123456789abcdef0123456789abcdef".to_owned();
        let listener = listen_tcp(&Out, "listen-tcp", Some(&token)).unwrap();
        let address = SocketAddr::from(([127, 0, 0, 1], listener.local_addr().unwrap().port()));
        assert!(matches!(reach(address, &token), Reached::Listener));
    }

    #[test]
    fn a_host_without_another_address_has_nothing_to_reach_there() {
        assert!(matches!(connect_host_addresses(None), Attempt::Refused(_)));
        assert!(matches!(
            connect_host_addresses(Some(&String::new())),
            Attempt::Refused(_)
        ));
        // An address of this machine itself is reached, whatever answers.
        assert!(matches!(
            connect_host_addresses(Some(&"127.0.0.1".to_owned())),
            Attempt::Allowed(_)
        ));
        assert!(matches!(
            connect_host_addresses(Some(&"not-an-address".to_owned())),
            Attempt::Unknown(_)
        ));
    }

    #[test]
    fn the_tokens_of_a_run_travel_on_standard_input_and_nothing_else_does() {
        let arguments = [
            "data=/var/lib/openseat/probes/abc/first",
            "token=0123",
            "host_port=4000",
            "host_token=4567",
            "peer_token=89ab",
        ];
        let (tokens, open): (Vec<&str>, Vec<&str>) =
            arguments.iter().partition(|a| is_token_argument(a));
        assert_eq!(tokens, ["token=0123", "host_token=4567", "peer_token=89ab"]);
        assert_eq!(
            open,
            ["data=/var/lib/openseat/probes/abc/first", "host_port=4000"]
        );
        // What the unit reads back: only tokens, whatever else is there.
        let input = "token=0123\nhost_token=4567\ndata=/etc\nnot an argument\n";
        assert_eq!(
            token_arguments(input.as_bytes()),
            ["token=0123", "host_token=4567"]
        );
        assert!(token_arguments(&b""[..]).is_empty());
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
