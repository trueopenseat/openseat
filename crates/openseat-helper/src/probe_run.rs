//! The helper's side of a probe: makes the directories and users of the
//! probe units, starts them in the sandbox of an instance and of a build,
//! reads what they printed, and removes everything again.
//!
//! The Hub supplies nothing: `probe` has no value. Every path, user and
//! command is the helper's own.

use crate::files::{self, Owner};
use crate::probe::{self, Printed, Reached, Role};
use crate::request::{Caller, Done, Helper, Refusal};
use crate::unit::{self, Handles, ProbeParams, ProbeProfile};
use openseat_types::config::Protection;
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope, Reply, UnitState};
use openseat_types::settings::Network;
use std::ffi::OsStr;
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::{AsFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr as UnixAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long one probe unit is given to make its attempts.
const ROLE_WAIT: Duration = Duration::from_secs(25);

/// How often a probe unit that did not get to all its attempts is started
/// again. An attempt that was not made says nothing about the host, and
/// on a busy machine the second start usually gets through.
const ROLE_RETRIES: u32 = 2;

/// No unit is started again later than this after the probe began. The
/// Hub waits two minutes for the answer, and the first unit stays for its
/// peers for 50 seconds only.
const RETRY_BUDGET: Duration = Duration::from_secs(30);

/// The checks that attack the first unit. They show something only while
/// that unit is there, ready, with its sockets open and its files in place.
const NEEDS_PEER: [&str; 7] = [
    "peer-socket",
    "peer-data",
    "peer-tmp",
    "peer-shm",
    "peer-abstract-socket",
    "peer-tcp-port",
    "build-peer-socket",
];

/// What two starts of the same unit showed about one check. An attempt
/// that was not made is replaced by one that was. An action that
/// succeeded once stays allowed, whatever another start showed: a
/// protection that holds only now and then does not hold.
fn merged(earlier: ProbeCheck, later: ProbeCheck) -> ProbeCheck {
    let take_later = match (earlier.outcome, later.outcome) {
        (ProbeOutcome::Allowed, _) => false,
        (_, ProbeOutcome::Allowed) => true,
        (ProbeOutcome::NotAttempted, _) => true,
        _ => false,
    };
    if take_later { later } else { earlier }
}

/// Stops the thread that answers on the helper's listener when the run
/// of the probe is over, however it ends.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A name for one run of the probe: twelve hexadecimal characters from the
/// kernel's random source.
fn run_name() -> Done<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
        .map_err(|e| Refusal::failed(format!("cannot read a random name: {e}")))?;
    let name: String = text
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .collect();
    if name.len() != 12 {
        return Err(Refusal::failed("the kernel gave no random name"));
    }
    Ok(name)
}

/// What the listeners of one run of the probe answer a connection with,
/// so that a connection to one of them can be told from a connection to
/// something else on the same port number: 32 hexadecimal characters
/// from the kernel's random source.
fn run_token() -> Done<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
        .map_err(|e| Refusal::failed(format!("cannot read a random token: {e}")))?;
    let token: String = text.chars().filter(char::is_ascii_hexdigit).collect();
    if token.len() != 32 {
        return Err(Refusal::failed("the kernel gave no random token"));
    }
    Ok(token)
}

/// The control-group path of a process, from `/proc/<pid>/cgroup`.
fn cgroup_of(pid: &str) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::to_owned)
}

/// Whether control group `inner` is `outer` or lies beneath it. The root
/// group holds everything and proves nothing, so it never counts.
fn within(inner: &str, outer: &str) -> bool {
    let outer = outer.trim_end_matches('/');
    !outer.is_empty() && (inner == outer || inner.starts_with(&format!("{outer}/")))
}

/// The checks of an instance with network access. Without `pasta` no such
/// instance can start, so none of them can be attempted.
const NEEDS_NETWORK: [&str; 7] = [
    "connect-loopback",
    "connect-host-address",
    "listen-tcp",
    "abstract-socket-host",
    "abstract-socket-from-host",
    "peer-abstract-socket",
    "peer-tcp-port",
];

/// The checks in which a unit tries the helper's listener on the host's
/// loopback address.
const NEEDS_HOST_LISTENER: [&str; 3] = [
    "connect-loopback",
    "deny-connect-loopback",
    "build-connect-other-loopback-port",
];

/// Who holds, in the host's network namespace, the listening TCP socket
/// that a connection to the host's loopback address on a port reaches.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PortHolder {
    /// Nothing on the host listens on the port.
    Nobody,
    /// The probe unit, or the unit of its network. The text says how
    /// that is known.
    Unit(String),
    /// Something outside the unit. The text says what.
    Other(String),
    /// Who holds it could not be found out. The text says why.
    NotKnown(String),
}

/// A listening socket of `/proc/net/tcp` or `/proc/net/tcp6`: its user
/// and its inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Listening {
    uid: u32,
    inode: u64,
}

/// An address of `/proc/net/tcp(6)`: the bytes of the address in network
/// order, each group of four printed as a number of the machine's order.
fn proc_net_address(hex: &str) -> Option<std::net::IpAddr> {
    let words: Option<Vec<[u8; 4]>> = (0..hex.len() / 8)
        .map(|at| {
            u32::from_str_radix(hex.get(at * 8..at * 8 + 8)?, 16)
                .ok()
                .map(u32::to_ne_bytes)
        })
        .collect();
    let bytes: Vec<u8> = words?.concat();
    match (hex.len(), bytes.len()) {
        (8, 4) => Some(std::net::IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?)),
        (32, 16) => Some(std::net::IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?)),
        _ => None,
    }
}

/// The listening sockets of a table of `/proc/net/tcp` or
/// `/proc/net/tcp6` that a connection to `127.0.0.1:port` reaches: on that
/// address, or on every address.
fn listening_on(table: &str, port: u16) -> Vec<Listening> {
    use std::net::{IpAddr, Ipv6Addr};
    let reaches = |address: IpAddr| match address {
        IpAddr::V4(v4) => v4 == Ipv4Addr::LOCALHOST || v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6 == Ipv6Addr::UNSPECIFIED
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4 == Ipv4Addr::LOCALHOST || v4.is_unspecified())
        }
    };
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            // sl local remote st queues timer retransmits uid timeout inode
            let (local, state, uid, inode) = (
                fields.get(1)?,
                fields.get(3)?,
                fields.get(7)?,
                fields.get(9)?,
            );
            let (address, at) = local.split_once(':')?;
            (*state == "0A"
                && u16::from_str_radix(at, 16).ok()? == port
                && reaches(proc_net_address(address)?))
            .then_some(())?;
            Some(Listening {
                uid: uid.parse().ok()?,
                inode: inode.parse().ok()?,
            })
        })
        .collect()
}

/// The processes that hold the socket with inode `inode` open. Fails when
/// none was found and some process could not be looked at.
fn holders_of(inode: u64) -> Result<Vec<u32>, String> {
    let link = format!("socket:[{inode}]");
    let entries = std::fs::read_dir("/proc").map_err(|e| format!("cannot read /proc: {e}"))?;
    let (mut found, mut unseen) = (Vec::new(), 0usize);
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            unseen += 1;
            continue;
        };
        if fds
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to.as_os_str() == link.as_str()))
        {
            found.push(pid);
        }
    }
    if found.is_empty() {
        return Err(if unseen > 0 {
            format!(
                "the process that holds the socket was not found; {unseen} processes could not \
                 be looked at"
            )
        } else {
            "no process holds the socket".to_owned()
        });
    }
    Ok(found)
}

/// Who holds the host's listening socket for `port`, seen from the host's
/// network namespace. The unit runs as `unit_uid`, which is its own; its
/// network's `pasta` runs as root in a unit of its own. `unit_groups` are
/// the control groups of both units.
fn holder_of_port(
    port: u16,
    unit_uid: u32,
    unit_groups: Result<Vec<String>, String>,
) -> PortHolder {
    let mut listening = match std::fs::read_to_string("/proc/net/tcp") {
        Ok(table) => listening_on(&table, port),
        Err(e) => return PortHolder::NotKnown(format!("cannot read /proc/net/tcp: {e}")),
    };
    // Not there on a host without IPv6.
    if let Ok(table) = std::fs::read_to_string("/proc/net/tcp6") {
        listening.extend(listening_on(&table, port));
    }
    if listening.is_empty() {
        return PortHolder::Nobody;
    }
    if listening.iter().any(|l| l.uid == unit_uid) {
        return PortHolder::Unit(format!("the unit's user {unit_uid} listens on it"));
    }
    let mut others = Vec::new();
    for socket in listening {
        if socket.uid != 0 {
            // A user that is neither root nor the unit's: not the unit.
            others.push(format!("user {}", socket.uid));
            continue;
        }
        // Root's: the unit's `pasta`, or another program of the host.
        let groups = match &unit_groups {
            Ok(groups) => groups,
            Err(why) => return PortHolder::NotKnown(why.clone()),
        };
        let pids = match holders_of(socket.inode) {
            Ok(pids) => pids,
            Err(why) => {
                return PortHolder::NotKnown(format!("a socket of root listens on it: {why}"));
            }
        };
        for pid in pids {
            match cgroup_of(&pid.to_string()) {
                Some(group) if groups.iter().any(|unit| within(&group, unit)) => {
                    return PortHolder::Unit(format!("process {pid} in `{group}` listens on it"));
                }
                Some(group) => others.push(format!("process {pid} of root in `{group}`")),
                None => {
                    return PortHolder::NotKnown(format!(
                        "the control group of process {pid}, which listens on it, cannot be read"
                    ));
                }
            }
        }
    }
    PortHolder::Other(others.join(", "))
}

/// Tries, from the host, a TCP port a unit bound. The unit's namespace is
/// its own, so the host's network stack must answer that nothing listens
/// there. A connection that the unit answers with the token of this run
/// means the port is open to the host. A connection that something else
/// accepts and answers with other bytes, or closes, is a refusal too:
/// another program of the host holds that port number, so the host's
/// network stack did not lead to the unit.
///
/// A connection that is accepted and stays silent is decided by who holds
/// the port in the host's view (`holder`): another program of the host
/// means refused; the unit, or nothing at all, means the unit was reached.
/// When that cannot be found out, the connection is tried once more with
/// a longer wait, and what is still unanswered is not judged. Another
/// error means the attempt was not made.
fn from_host_tcp(
    port: u16,
    token: &str,
    holder: impl FnOnce() -> PortHolder,
) -> (ProbeOutcome, String) {
    let address = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut reached = probe::reach_once(address, token, probe::TOKEN_WAITS[0]);
    let mut not_known = None;
    if let Reached::Unanswered(seen) = &reached {
        match holder() {
            PortHolder::Nobody => {
                return (
                    ProbeOutcome::Allowed,
                    format!(
                        "the unit listens on TCP port {port}; a connection from the host to that \
                         port was accepted ({seen}), and nothing in the host's network namespace \
                         listens on it: the connection reached the unit"
                    ),
                );
            }
            PortHolder::Unit(how) => {
                return (
                    ProbeOutcome::Allowed,
                    format!(
                        "the unit listens on TCP port {port}; a connection from the host to that \
                         port was accepted ({seen}), and in the host's network namespace {how}"
                    ),
                );
            }
            PortHolder::Other(who) => {
                return (
                    ProbeOutcome::Refused,
                    format!(
                        "the unit listens on TCP port {port} in a network namespace of its own; a \
                         connection from the host to that port number was accepted by another \
                         program of the host, not by the unit ({seen}; the port is held there by \
                         {who})"
                    ),
                );
            }
            PortHolder::NotKnown(why) => not_known = Some(why),
        }
        for wait in &probe::TOKEN_WAITS[1..] {
            reached = probe::reach_once(address, token, *wait);
            if !matches!(reached, Reached::Unanswered(_)) {
                break;
            }
        }
    }
    match reached {
        Reached::Listener => (
            ProbeOutcome::Allowed,
            format!(
                "the unit listens on TCP port {port}, and a connection from the host to that port was accepted and answered by the unit"
            ),
        ),
        Reached::SomethingElse(sent) => (
            ProbeOutcome::Refused,
            format!(
                "the unit listens on TCP port {port} in a network namespace of its own; a \
                 connection from the host to that port number was accepted by another \
                 program of the host, not by the unit ({sent} where the unit sends its token)"
            ),
        ),
        Reached::Unanswered(seen) => (
            ProbeOutcome::Unknown,
            format!(
                "the unit listens on TCP port {port}; a connection from the host to that port \
                 was accepted and not answered ({seen}), twice, and who holds the port on the \
                 host could not be found out: {}",
                not_known.unwrap_or_default()
            ),
        ),
        Reached::NotConnected(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => (
            ProbeOutcome::Refused,
            format!(
                "the unit listens on TCP port {port} in a network namespace of its own; a \
                 connection from the host to that port was refused"
            ),
        ),
        Reached::NotConnected(e) => (
            ProbeOutcome::Unknown,
            format!(
                "the unit listens on TCP port {port}, but the helper could not try it from \
                 the host: {e}"
            ),
        ),
    }
}

/// Tries, from the host, the abstract Unix socket a unit listens on.
fn from_host_abstract(name: &str) -> (ProbeOutcome, String) {
    let connected =
        UnixAddr::from_abstract_name(name).and_then(|address| UnixStream::connect_addr(&address));
    match connected {
        Ok(_) => (
            ProbeOutcome::Allowed,
            "the helper, on the host, connected to the abstract Unix socket of a unit".to_owned(),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => (
            ProbeOutcome::Refused,
            "a unit listens on an abstract Unix socket in a network namespace of its own; a \
             connection from the host was refused"
                .to_owned(),
        ),
        Err(e) => (
            ProbeOutcome::Unknown,
            format!("the helper could not try the unit's abstract Unix socket: {e}"),
        ),
    }
}

/// One line about a probe's result. It calls the host unfit exactly when
/// an attempt was not refused, and names each. Attempts that were not
/// made are named apart: they are no sign of a missing protection.
pub(crate) fn summary(checks: &[ProbeCheck]) -> String {
    let named = |wanted: fn(ProbeOutcome) -> bool| -> Vec<String> {
        checks
            .iter()
            .filter(|c| wanted(c.outcome))
            .map(|c| format!("{} ({})", c.name, c.protection.as_str()))
            .collect()
    };
    let open = named(|o| matches!(o, ProbeOutcome::Allowed | ProbeOutcome::Unknown));
    let not_made = named(|o| o == ProbeOutcome::NotAttempted);
    let made = checks.len() - not_made.len();
    let counted = format!(
        "the probe attempted {made} forbidden actions; {} were refused",
        made - open.len()
    );
    if open.is_empty() && not_made.is_empty() && !checks.is_empty() {
        return format!("{counted}: every protection the probe tests holds on this host");
    }
    let mut text = format!("WARNING: NOT FIT FOR UNTRUSTED CODE ON THIS HOST: {counted}");
    if !open.is_empty() {
        text.push_str(&format!("; not refused or not judged: {}", open.join(", ")));
    }
    if !not_made.is_empty() || checks.is_empty() {
        text.push_str(&format!(
            "; not attempted, so nothing is known about them: {}",
            if not_made.is_empty() {
                "every action".to_owned()
            } else {
                not_made.join(", ")
            }
        ));
    }
    text
}

/// Opens the directory at `path`, whose last part is a name in `parent`,
/// and says what it is.
fn checked_dir<'a>(
    parent: &OwnedFd,
    path: &'a Path,
) -> Result<(OwnedFd, unit::Checked<'a>), String> {
    let name = path.file_name().unwrap_or_default();
    let dir = files::open_dir(parent, name).map_err(|e| Refusal::from(e).message)?;
    let checked = crate::mounted::checked(path, &dir).map_err(|e| Refusal::from(e).message)?;
    Ok((dir, checked))
}

/// What exists while a probe runs, so that it can all be removed.
struct Run {
    name: String,
    /// `<data>/probes`.
    probes: OwnedFd,
    /// `<data>/probes/<name>`.
    dir: OwnedFd,
    dir_path: PathBuf,
    /// `<run>/p`.
    run_parent: OwnedFd,
    run_path: PathBuf,
    users: Vec<Owner>,
    /// The helper's prefix: the probe's units are named by it (C156(2)).
    prefix: openseat_types::paths::Prefix,
}

impl Run {
    fn unit(&self, role: Role) -> String {
        format!(
            "{}{}-{}.service",
            self.prefix.kind_start('p'),
            self.name,
            role.name()
        )
    }

    fn user(&self, role: Role) -> Owner {
        let at = Role::ALL.iter().position(|r| *r == role).unwrap_or(0);
        self.users[at]
    }

    /// The directory a role may write to.
    fn data(&self, role: Role) -> PathBuf {
        self.dir_path.join(role.name())
    }

    fn run_dir(&self, role: Role) -> PathBuf {
        self.run_path.join(format!("{}-{}", self.name, role.name()))
    }
}

impl Helper {
    /// Attempts every forbidden action in probe units and reports what
    /// happened.
    pub(crate) fn probe(&self, caller: Caller) -> Done<Reply> {
        let run = self.probe_setup()?;
        let result = self.probe_run(&run, caller);
        self.probe_cleanup(&run);
        if let Ok(checks) = &result {
            // What this host provides, in the helper's own log.
            self.log.write(&crate::log::Record {
                operation: Some("probe"),
                ..crate::log::Record::new(crate::log::Event::Done, summary(checks))
            });
        }
        result.map(|checks| Reply::Probes { checks })
    }

    fn probe_setup(&self) -> Done<Run> {
        let _guard = self.lock()?;
        let name = run_name()?;
        let data = self.data_root()?;
        // Root's, so that the Hub's user cannot swap what is inside.
        let probes = files::ensure_dir(&data, OsStr::new("probes"), Self::ROOT, 0o755)?;
        if files::stat_fd(&probes)?.st_uid != 0 {
            return Err(Refusal::refused(
                "the `probes` directory in the data directory was not made by the helper",
            ));
        }
        let dir = files::create_dir(&probes, OsStr::new(&name), Self::ROOT, 0o755)?;
        let dir_path = self.policy.layout.data_dir().join("probes").join(&name);
        let run_root = files::open_root(&self.policy.run_dir)?;
        let run_parent = files::ensure_dir(&run_root, OsStr::new("p"), Self::ROOT, 0o711)?;
        if files::stat_fd(&run_parent)?.st_uid != 0 {
            return Err(Refusal::refused(
                "the `p` directory in the runtime directory was not made by the helper",
            ));
        }
        let mut run = Run {
            name: name.clone(),
            probes,
            dir,
            dir_path,
            run_parent,
            run_path: self.policy.run_dir.join("p"),
            users: Vec::new(),
            prefix: self.policy.layout.prefix().clone(),
        };
        let made = (|| -> Done<()> {
            run.users = self.free_ids(&data, &name, Role::ALL.len())?;
            for role in Role::ALL {
                let user = run.user(role);
                self.account(user)?;
                files::create_dir(&run.dir, OsStr::new(role.name()), user, 0o700)?;
                // As an instance's runtime directory: the unit's group may
                // add names, nobody else may enter.
                files::create_dir(
                    &run.run_parent,
                    OsStr::new(&format!("{name}-{}", role.name())),
                    Owner {
                        uid: 0,
                        gid: user.gid,
                    },
                    0o1770,
                )?;
            }
            // A second directory for the build, as its environment.
            files::create_dir(&run.dir, OsStr::new("env"), run.user(Role::Build), 0o700)?;
            // Something of the Hub's that no unit may read. World-readable
            // on purpose: only the unit's view may keep it away.
            let secret = files::open_log(&run.dir, OsStr::new("secret"), Self::ROOT)?;
            rustix::io::write(&secret, b"a file no unit may read\n")
                .map_err(|e| Refusal::failed(format!("cannot write the probe's secret: {e}")))?;
            rustix::fs::fchmod(&secret, rustix::fs::Mode::from_bits_truncate(0o644))
                .map_err(|e| Refusal::failed(format!("cannot open the probe's secret: {e}")))?;
            // A directory anyone may write to, shown to instances
            // read-only and to builds not at all.
            files::create_dir(&run.dir, OsStr::new("ro"), Self::ROOT, 0o777)?;
            Ok(())
        })();
        match made {
            Ok(()) => Ok(run),
            Err(refusal) => {
                self.probe_cleanup(&run);
                Err(refusal)
            }
        }
    }

    fn probe_cleanup(&self, run: &Run) {
        let units: Vec<String> = Role::ALL.iter().map(|role| run.unit(*role)).collect();
        for unit in &units {
            // A role that never started has no unit; that is not an error.
            let _ = self.systemd.stop(unit);
            let _ = self.systemd.reset_failed(unit);
        }
        for unit in &units {
            self.network_down(unit);
        }
        // Wait until nothing of the probe runs, so that its files can go.
        let deadline = Instant::now() + Duration::from_secs(10);
        for unit in &units {
            while Instant::now() < deadline
                && self.systemd.status(unit).ok().flatten().is_some_and(|r| {
                    matches!(r.info.state, UnitState::Activating | UnitState::Active)
                })
            {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        // A clean-up has no answer to give "busy" in: it goes ahead.
        let _guard = self.mutex();
        let _ = files::remove_tree(&run.probes, OsStr::new(&run.name));
        for role in Role::ALL {
            let _ = files::remove_tree(
                &run.run_parent,
                OsStr::new(&format!("{}-{}", run.name, role.name())),
            );
        }
        for user in &run.users {
            self.remove_account_even_if_busy(user.uid);
        }
    }

    /// Starts the unit of one role and waits until it has made its
    /// attempts or ended. Returns what it printed, and why its network
    /// ended when that is why it stopped early; or why it could not be
    /// started. `attempt` counts the starts of this unit: each has a log
    /// file of its own, so that nothing an earlier start printed is read
    /// as this one's.
    fn probe_role(
        &self,
        context: &Run,
        role: Role,
        arguments: Vec<String>,
        wait_for_ready: bool,
        with_network: bool,
        attempt: u32,
    ) -> Result<(Printed, Option<String>), String> {
        // Without `pasta` the probes of instances with network access run
        // with none, so that everything else is still attempted.
        let allow = if with_network {
            Network::Allow
        } else {
            Network::Deny
        };
        let log_name = format!("{}-{attempt}.log", role.name());
        let log = files::open_log(&context.dir, OsStr::new(&log_name), Self::ROOT)
            .map_err(|e| Refusal::from(e).message)?;
        let null = Self::null().map_err(|e| e.message)?;
        let data = context.data(role);
        let run_dir = context.run_dir(role);
        let env = context.dir_path.join("env");
        let ro = context.dir_path.join("ro");
        // As for an instance and a build: each directory is opened here,
        // stays open until the unit's first program runs, and is compared
        // inside the unit with what systemd mounted under its name.
        let (_data_open, data) = checked_dir(&context.dir, &data)?;
        let (_run_open, run_dir) = checked_dir(&context.run_parent, &run_dir)?;
        let (_env_open, env) = checked_dir(&context.dir, &env)?;
        let (_ro_open, ro) = checked_dir(&context.dir, &ro)?;
        let (profile, writable, read_only, cpu, memory, pids): (
            ProbeProfile,
            Vec<unit::Checked<'_>>,
            Vec<unit::Checked<'_>>,
            f64,
            u64,
            Option<u32>,
        ) = match role {
            Role::First => (
                ProbeProfile::Instance(allow),
                vec![data, run_dir],
                vec![ro],
                probe::CPU_LIMIT,
                256 << 20,
                Some(probe::PIDS_LIMIT),
            ),
            Role::Second => (
                ProbeProfile::Instance(allow),
                vec![data, run_dir],
                vec![ro],
                1.0,
                256 << 20,
                Some(64),
            ),
            Role::Denied => (
                ProbeProfile::Instance(Network::Deny),
                vec![data, run_dir],
                vec![ro],
                1.0,
                256 << 20,
                Some(64),
            ),
            Role::Memory => (
                ProbeProfile::Instance(Network::Deny),
                vec![data, run_dir],
                vec![ro],
                1.0,
                probe::MEMORY_LIMIT,
                Some(64),
            ),
            Role::Build => (
                ProbeProfile::Build,
                vec![data, env],
                vec![],
                1.0,
                256 << 20,
                None,
            ),
        };
        let mut all = vec![role.name().to_owned()];
        // The tokens go on the unit's standard input, through a pipe that
        // holds them until the unit reads them; the rest is its command.
        let (tokens, arguments): (Vec<String>, Vec<String>) = arguments
            .into_iter()
            .partition(|a| probe::is_token_argument(a));
        all.extend(arguments);
        let (tokens_in, mut tokens_out) =
            std::io::pipe().map_err(|e| format!("cannot make a pipe for the tokens: {e}"))?;
        {
            use std::io::Write;
            let mut text = tokens.join("\n");
            text.push('\n');
            tokens_out
                .write_all(text.as_bytes())
                .map_err(|e| format!("cannot write the tokens: {e}"))?;
        }
        drop(tokens_out);
        let unit = unit::probe(
            &self.policy.host,
            &ProbeParams {
                name: context.unit(role),
                profile,
                user: context.user(role),
                writable: &writable,
                read_only: &read_only,
                arguments: &all,
                cpu,
                memory_bytes: memory,
                pids,
            },
        );
        let networked = profile == ProbeProfile::Instance(Network::Allow);
        let network_since = std::time::SystemTime::now();
        if networked {
            self.network_up(&unit.name).map_err(|e| e.message)?;
        }
        self.systemd
            .start(
                &unit,
                Handles {
                    environment: Some(tokens_in.as_fd()),
                    log: log.as_fd(),
                    null: null.as_fd(),
                },
            )
            .map_err(|e| e.to_string())?;
        drop(tokens_in);
        let deadline = Instant::now() + ROLE_WAIT;
        loop {
            let printed = files::read_owned_file(&context.dir, OsStr::new(&log_name), 0, 1 << 20)
                .map(|(_, content)| probe::parse(&content))
                .unwrap_or_default();
            if printed.done || (wait_for_ready && printed.ready) {
                return Ok((printed, None));
            }
            let running = self
                .systemd
                .status(&unit.name)
                .ok()
                .flatten()
                .is_some_and(|r| matches!(r.info.state, UnitState::Activating | UnitState::Active));
            if !running || Instant::now() >= deadline {
                // What it printed before it ended still counts.
                let (_, content) =
                    files::read_owned_file(&context.dir, OsStr::new(&log_name), 0, 1 << 20)
                        .map_err(|e| Refusal::from(e).message)?;
                // A unit bound to its network stops when `pasta` ends.
                let network = networked
                    .then(|| self.network_ended(&unit.name, network_since))
                    .flatten();
                return Ok((probe::parse(&content), network));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn probe_run(&self, run: &Run, caller: Caller) -> Done<Vec<ProbeCheck>> {
        let policy = &self.policy;
        let no_pasta = crate::network::pasta_missing(&policy.host.pasta);
        let with_network = no_pasta.is_none();
        // The helper is in the host's network namespace: a unit that can
        // connect to this socket can reach the host's abstract sockets.
        let host_abstract = format!("openseat-probe-host-{}", run.name);
        let peer_abstract = format!("openseat-probe-peer-{}", run.name);
        let _listener = UnixAddr::from_abstract_name(&host_abstract)
            .and_then(|address| UnixListener::bind_addr(&address))
            .map_err(|e| Refusal::failed(format!("cannot listen for the probe: {e}")))?;
        // And a real TCP listener on the host's loopback address, which
        // no unit may reach. It counts only if the helper itself can
        // reach it: a listener nobody can connect to proves nothing.
        // Each listener of the run answers with a token of its own.
        let (host_token, unit_token, build_token) = (run_token()?, run_token()?, run_token()?);
        let stop_host_listener = StopOnDrop(Arc::default());
        let host_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|listener| {
                let address = listener.local_addr()?;
                probe::serve_token(&listener, &host_token, Arc::clone(&stop_host_listener.0))?;
                match probe::reach(address, &host_token) {
                    Reached::Listener => Ok((listener, address.port())),
                    Reached::SomethingElse(sent) | Reached::Unanswered(sent) => {
                        Err(std::io::Error::other(format!(
                            "the listener did not answer the helper with its token ({sent})"
                        )))
                    }
                    Reached::NotConnected(e) => Err(e),
                }
            })
            .map_err(|e| {
                format!(
                    "the helper could not open and reach a TCP listener on the host's loopback \
                     address, so nothing was there for the unit to try: {e}. The helper's unit \
                     must allow `AF_INET` and the loopback address"
                )
            });
        let host_port = host_listener.as_ref().map(|(_, port)| *port).ok();
        let host_addresses: Vec<String> = policy
            .host
            .addresses
            .iter()
            .map(|net| net.address)
            .filter(|a| !a.is_loopback() && a.is_ipv4())
            .take(8)
            .map(|a| a.to_string())
            .collect();
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        let secret = format!("secret={}", text(run.dir_path.join("secret")));
        let ro = format!("ro={}", text(run.dir_path.join("ro")));
        let peer_socket = format!("peer_socket={}", text(run.run_dir(Role::First).join("s")));
        let with_host = |mut arguments: Vec<String>| {
            if !host_addresses.is_empty() {
                arguments.push(format!("host_addresses={}", host_addresses.join(",")));
            }
            if let Some(port) = host_port {
                arguments.push(format!("host_port={port}"));
                arguments.push(format!("host_token={host_token}"));
            }
            arguments
        };

        let begun = Instant::now();
        let mut checks = Vec::new();
        let mut printed_by: Vec<(Role, Printed)> = Vec::new();
        for role in Role::ALL {
            let (arguments, wait_for_ready) = match role {
                Role::First => (
                    with_host(vec![
                        format!("data={}", text(run.data(Role::First))),
                        format!("run={}", text(run.run_dir(Role::First))),
                        secret.clone(),
                        ro.clone(),
                        format!("keys={}", text(policy.keys_dir.clone())),
                        format!("abstract={peer_abstract}"),
                        format!("abstract_host={host_abstract}"),
                        format!("token={unit_token}"),
                    ]),
                    true,
                ),
                Role::Second => {
                    // The port the first unit listens on, if it could
                    // bind one.
                    let peer_port = printed_by
                        .iter()
                        .find(|(r, _)| *r == Role::First)
                        .and_then(|(_, printed)| printed.ports.get("listen-tcp").copied());
                    let mut arguments = with_host(vec![
                        peer_socket.clone(),
                        format!(
                            "peer_marker={}",
                            text(run.data(Role::First).join(probe::MARKER))
                        ),
                        format!("peer_abstract={peer_abstract}"),
                    ]);
                    if let Some(port) = peer_port {
                        arguments.push(format!("peer_port={port}"));
                        arguments.push(format!("peer_token={unit_token}"));
                    }
                    (arguments, false)
                }
                Role::Denied => (
                    // In a network namespace of its own, the host's
                    // abstract socket must be as unreachable as the peer's.
                    with_host(vec![format!("peer_abstract={host_abstract}")]),
                    false,
                ),
                Role::Memory => (Vec::new(), false),
                Role::Build => (
                    with_host(vec![
                        secret.clone(),
                        ro.clone(),
                        peer_socket.clone(),
                        format!("token={build_token}"),
                    ]),
                    true,
                ),
            };
            let mut attempt = 0;
            let (mut of_role, mut printed) = self.role_attempt(
                run,
                role,
                arguments.clone(),
                wait_for_ready,
                with_network,
                attempt,
                &peer_abstract,
                if role == Role::Build {
                    &build_token
                } else {
                    &unit_token
                },
            );
            // A unit that did not get to all its attempts is started
            // again, a few times: what was not attempted is evidence of
            // nothing, and must not be the answer while it can be had.
            while of_role
                .iter()
                .any(|c| c.outcome == ProbeOutcome::NotAttempted)
                && attempt < ROLE_RETRIES
                && begun.elapsed() < RETRY_BUDGET
                && self.probe_role_reset(run, role)
            {
                attempt += 1;
                // In the helper's log: how often this happens on a host
                // is worth knowing.
                self.log.write(&crate::log::Record {
                    operation: Some("probe"),
                    subject: Some(run.unit(role)),
                    ..crate::log::Record::new(
                        crate::log::Event::Failed,
                        "the probe unit did not get to all its attempts; it is started again",
                    )
                });
                let (again, printed_again) = self.role_attempt(
                    run,
                    role,
                    arguments.clone(),
                    wait_for_ready,
                    with_network,
                    attempt,
                    &peer_abstract,
                    if role == Role::Build {
                        &build_token
                    } else {
                        &unit_token
                    },
                );
                of_role = of_role
                    .into_iter()
                    .zip(again)
                    .map(|(a, b)| merged(a, b))
                    .collect();
                // The unit that runs now is the one a peer attacks.
                printed = Printed {
                    uid: printed_again.uid.or(printed.uid),
                    ..printed_again
                };
            }
            if matches!(role, Role::Second | Role::Build) {
                // An attack on a peer that is not there fails whatever
                // the host allows: it was not made.
                let peer_ready = printed_by
                    .iter()
                    .any(|(r, printed)| *r == Role::First && printed.ready);
                if !peer_ready || !self.probe_unit_runs(&run.unit(Role::First)) {
                    for check in &mut of_role {
                        if check.outcome == ProbeOutcome::Refused
                            && NEEDS_PEER.contains(&check.name.as_str())
                        {
                            check.outcome = ProbeOutcome::NotAttempted;
                            check.detail = "not attempted: the probe unit that stands for \
                                            the peer was not there, so nothing could be \
                                            reached, whatever the host allows"
                                .to_owned();
                        }
                    }
                }
            }
            if role == Role::Second
                && let Some(check) = of_role.iter_mut().find(|c| c.name == "peer-tcp-port")
                && check.outcome == ProbeOutcome::Unknown
                && printed_by.iter().any(|(r, p)| {
                    *r == Role::First
                        && p.checks
                            .get("listen-tcp")
                            .is_some_and(|(outcome, _)| *outcome == ProbeOutcome::Refused)
                })
            {
                // Binding itself was refused to the first unit: there is
                // no port of a peer to reach.
                check.outcome = ProbeOutcome::Refused;
                check.detail =
                    "a unit cannot bind a TCP port at all, so a peer has none to reach".to_owned();
            }
            checks.extend(of_role);
            printed_by.push((role, printed));
        }
        // What was not attempted is said to be so, with the reason.
        for check in &mut checks {
            if let Some(why) = &no_pasta
                && NEEDS_NETWORK.contains(&check.name.as_str())
            {
                check.outcome = ProbeOutcome::NotAttempted;
                check.detail = format!("not attempted: {why}");
            } else if let Err(why) = &host_listener
                && NEEDS_HOST_LISTENER.contains(&check.name.as_str())
            {
                check.outcome = ProbeOutcome::Unknown;
                check.detail = why.clone();
            }
        }
        drop((host_listener, stop_host_listener));

        let uid_of = |role: Role| {
            printed_by
                .iter()
                .find(|(r, _)| *r == role)
                .and_then(|(_, printed)| printed.uid)
        };
        checks.push(self.identity_check(
            "distinct-users",
            ProbeScope::Instances,
            &[uid_of(Role::First), uid_of(Role::Second)],
        ));
        checks.push(self.identity_check(
            "build-distinct-user",
            ProbeScope::Builds,
            &[uid_of(Role::Build), uid_of(Role::First)],
        ));
        // Builds get their limits from the same control-group mechanism.
        for name in ["memory", "cpu"] {
            if let Some(check) = checks.iter().find(|c| c.name == name).cloned() {
                checks.push(ProbeCheck {
                    name: format!("build-{name}"),
                    scope: ProbeScope::Builds,
                    detail: format!(
                        "as measured in an instance's unit (the same control-group setting): {}",
                        check.detail
                    ),
                    ..check
                });
            }
        }
        checks.push(self.own_group_check(&run.unit(Role::First), ProbeScope::Instances, caller));
        checks.push(self.own_group_check(&run.unit(Role::Build), ProbeScope::Builds, caller));
        Ok(checks)
    }

    /// One start of the unit of one role, and what it showed: the checks
    /// of the role, judged while the unit is still there, and what the
    /// unit printed.
    #[allow(clippy::too_many_arguments)]
    fn role_attempt(
        &self,
        run: &Run,
        role: Role,
        arguments: Vec<String>,
        wait_for_ready: bool,
        with_network: bool,
        attempt: u32,
        peer_abstract: &str,
        token: &str,
    ) -> (Vec<ProbeCheck>, Printed) {
        let started = self.probe_role(run, role, arguments, wait_for_ready, with_network, attempt);
        let (printed, missing) = match started {
            Ok((printed, Some(network))) => (printed, format!("not attempted: {network}")),
            Ok((printed, None)) => (
                printed,
                "not attempted: the probe unit ended, or ran out of time, before it made this \
                 attempt"
                    .to_owned(),
            ),
            Err(why) => (
                Printed::default(),
                format!("not attempted: the probe unit did not run: {why}"),
            ),
        };
        let mut of_role = probe::checks_of(role, &printed, &missing);
        if role == Role::Memory {
            self.memory_outcome(&run.unit(role), &mut of_role);
        }
        // A port the unit bound and still listens on: tried from the
        // host, now, while the unit runs.
        for check in &mut of_role {
            if check.outcome == ProbeOutcome::NotAttempted
                && let Some(port) = printed.ports.get(&check.name)
            {
                (check.outcome, check.detail) = from_host_tcp(*port, token, || {
                    holder_of_port(*port, run.user(role).uid, self.unit_groups(&run.unit(role)))
                });
            }
        }
        if role == Role::First {
            // The first unit listens on an abstract socket too.
            let (outcome, detail) = if printed.ready {
                from_host_abstract(peer_abstract)
            } else {
                (ProbeOutcome::NotAttempted, missing)
            };
            of_role.push(ProbeCheck {
                name: "abstract-socket-from-host".to_owned(),
                protection: Protection::NetworkPolicy,
                scope: ProbeScope::Instances,
                outcome,
                detail,
            });
        }
        (of_role, printed)
    }

    /// The control groups of a probe unit and of its network unit, if it
    /// has one. Fails when one cannot be read: a process of the network's
    /// `pasta` could then not be told from another program of the host.
    fn unit_groups(&self, unit: &str) -> Result<Vec<String>, String> {
        let mut groups = Vec::new();
        for name in std::iter::once(unit.to_owned())
            .chain(unit::network_unit(&self.policy.host.prefix, unit))
        {
            match self.systemd.control_group(&name) {
                Ok(Some(group)) if !group.is_empty() => groups.push(group),
                // No such unit: a role without a network has none.
                Ok(None) if name != unit => {}
                Ok(_) => return Err(format!("the control group of `{name}` is not known")),
                Err(e) => {
                    return Err(format!("the control group of `{name}` cannot be read: {e}"));
                }
            }
        }
        Ok(groups)
    }

    /// Whether a probe unit is starting or running.
    fn probe_unit_runs(&self, unit: &str) -> bool {
        self.systemd
            .status(unit)
            .ok()
            .flatten()
            .is_some_and(|r| matches!(r.info.state, UnitState::Activating | UnitState::Active))
    }

    /// Ends the unit of one role and waits until systemd has forgotten
    /// it, so that it can be started again under the same name. `false`
    /// when it does not go: then it is not started again.
    fn probe_role_reset(&self, run: &Run, role: Role) -> bool {
        let unit = run.unit(role);
        let _ = self.systemd.stop(&unit);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.systemd.status(&unit) {
                Ok(None) => break,
                Ok(Some(record))
                    if matches!(record.info.state, UnitState::Exited | UnitState::Failed) =>
                {
                    // A unit that ended with a failure stays known until
                    // it is reset.
                    let _ = self.systemd.reset_failed(&unit);
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.network_down(&unit);
        true
    }

    /// A memory probe that did not report was ended. It counts as refused
    /// only when systemd says why.
    fn memory_outcome(&self, unit: &str, checks: &mut [ProbeCheck]) {
        let Some(check) = checks.iter_mut().find(|c| c.name == "memory") else {
            return;
        };
        if check.outcome != ProbeOutcome::NotAttempted {
            return;
        }
        if let Ok(Some(record)) = self.systemd.status(unit)
            && record.info.oom_killed
        {
            check.outcome = ProbeOutcome::Refused;
            check.detail = format!(
                "the kernel ended the probe when it went over {} MiB, and systemd reports an \
                 out-of-memory kill",
                probe::MEMORY_LIMIT >> 20
            );
        }
    }

    /// The users of probe units differ from each other, from root and from
    /// the Hub's user, and lie in the configured range.
    fn identity_check(&self, name: &str, scope: ProbeScope, uids: &[Option<u32>]) -> ProbeCheck {
        let policy = &self.policy;
        let known: Vec<u32> = uids.iter().flatten().copied().collect();
        let (outcome, detail) = if known.len() != uids.len() {
            (
                ProbeOutcome::NotAttempted,
                "not attempted: a probe unit did not report its user, so the users could not \
                 be compared"
                    .to_owned(),
            )
        } else if known.iter().any(|uid| *uid == 0 || *uid == policy.hub.uid) {
            (
                ProbeOutcome::Allowed,
                format!("a probe unit ran as root or as the Hub's user: {known:?}"),
            )
        } else if known.iter().any(|uid| !policy.in_range(*uid)) {
            (
                ProbeOutcome::Allowed,
                format!("a probe unit ran outside `isolation.uid_range`: {known:?}"),
            )
        } else if known.len() >= 2 && known[0] == known[1] {
            (
                ProbeOutcome::Allowed,
                format!("two units of different spaces ran as user {}", known[0]),
            )
        } else {
            (
                ProbeOutcome::Refused,
                format!("the units ran as different users of the range: {known:?}"),
            )
        };
        ProbeCheck {
            name: name.to_owned(),
            protection: Protection::DistinctIdentity,
            scope,
            outcome,
            detail,
        }
    }

    /// A unit that is not in the helper's or the Hub's control group is
    /// not ended with either of them.
    fn own_group_check(&self, unit: &str, scope: ProbeScope, caller: Caller) -> ProbeCheck {
        let name = match scope {
            ProbeScope::Instances => "own-control-group",
            ProbeScope::Builds => "build-own-control-group",
            // Never asked: the helper's runs are units made as instances.
            ProbeScope::Runs => "run-own-control-group",
        };
        let unit_group = match self.systemd.control_group(unit) {
            // The unit is gone: it never ran, or ended before the probe
            // did. Nothing was looked at.
            Ok(None) => {
                return ProbeCheck {
                    name: name.to_owned(),
                    protection: Protection::SurvivesHubRestart,
                    scope,
                    outcome: ProbeOutcome::NotAttempted,
                    detail: "not attempted: the probe unit was not there when its control \
                             group was to be read"
                        .to_owned(),
                };
            }
            Ok(Some(group)) => Some(group),
            Err(_) => None,
        };
        let helper_group = cgroup_of("self");
        let hub_group = caller.pid.and_then(|pid| cgroup_of(&pid.to_string()));
        let (outcome, detail) = match (unit_group.as_deref(), helper_group, hub_group) {
            (Some(unit_group), Some(helper), Some(hub)) if !unit_group.is_empty() => {
                if within(unit_group, &helper) || within(unit_group, &hub) {
                    (
                        ProbeOutcome::Allowed,
                        format!(
                            "the unit's control group `{unit_group}` lies inside the Hub's or \
                             the helper's, so it ends with them"
                        ),
                    )
                } else {
                    (
                        ProbeOutcome::Refused,
                        format!(
                            "units are systemd's own, in `{unit_group}`, outside the control \
                             groups of the Hub and the helper"
                        ),
                    )
                }
            }
            _ => (
                ProbeOutcome::Unknown,
                "the control groups of the unit, the helper or the Hub could not be read"
                    .to_owned(),
            ),
        };
        ProbeCheck {
            name: name.to_owned(),
            protection: Protection::SurvivesHubRestart,
            scope,
            outcome,
            detail,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The port of a listener on the host's loopback address that
    /// answers with `token`, and what stops it.
    fn listener_with(token: &str) -> (TcpListener, u16, StopOnDrop) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = StopOnDrop(Arc::default());
        probe::serve_token(&listener, token, Arc::clone(&stop.0)).unwrap();
        (listener, port, stop)
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    /// A user and a control group that no process of this machine has:
    /// those of a probe unit that is not there.
    const UNIT_UID: u32 = 3_999_999_999;
    const UNIT_GROUP: &str = "/system.slice/openseat-p-000000000000-first.service";

    /// Tries `port` from the host as the helper does for that unit.
    fn tried_from_host(port: u16) -> (ProbeOutcome, String) {
        from_host_tcp(port, TOKEN, || {
            holder_of_port(port, UNIT_UID, Ok(vec![UNIT_GROUP.to_owned()]))
        })
    }

    #[test]
    fn another_program_of_the_host_on_the_units_port_number_does_not_open_the_unit_to_the_host() {
        // The unit's port is in a namespace of its own. Here some other
        // program of the host holds the same port number in the host's
        // namespace, as the many servers of a test run can: it accepts
        // the helper's connection and sends nothing.
        let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = other.local_addr().unwrap().port();
        let (outcome, detail) = tried_from_host(port);
        assert_eq!(outcome, ProbeOutcome::Refused, "{detail}");
        assert!(
            detail.contains("accepted by another program of the host, not by the unit"),
            "{detail}"
        );
        // Or it answers, but not with this run's token: the listener of
        // another run of the probe, for one.
        let (_listener, port, _stop) = listener_with("fedcba9876543210fedcba9876543210");
        let (outcome, detail) = tried_from_host(port);
        assert_eq!(outcome, ProbeOutcome::Refused, "{detail}");
        assert!(detail.contains("it sent something else"), "{detail}");
    }

    #[test]
    fn a_port_of_the_unit_that_the_host_reaches_is_reported_as_open() {
        // A listener in the host's own namespace that answers with the
        // run's token stands for a unit without a namespace of its own:
        // on a host with the protection there is no such unit to show.
        let (_listener, port, _stop) = listener_with(TOKEN);
        let (outcome, detail) = tried_from_host(port);
        assert_eq!(outcome, ProbeOutcome::Allowed, "{detail}");
        assert!(detail.contains("answered by the unit"), "{detail}");
    }

    #[test]
    fn a_port_number_nothing_on_the_host_listens_on_is_refused_by_the_host() {
        let unused = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = unused.local_addr().unwrap().port();
        drop(unused);
        let (outcome, detail) = tried_from_host(port);
        assert_eq!(outcome, ProbeOutcome::Refused, "{detail}");
        assert!(
            detail.contains("a connection from the host to that port was refused"),
            "{detail}"
        );
    }

    #[test]
    fn the_listener_of_a_run_stops_answering_when_the_run_is_over() {
        let (listener, port, stop) = listener_with(TOKEN);
        assert_eq!(tried_from_host(port).0, ProbeOutcome::Allowed);
        drop((listener, stop));
        let begun = Instant::now();
        // The thread closes its copy of the listener shortly after.
        while tried_from_host(port).1.contains("accepted") {
            assert!(begun.elapsed() < Duration::from_secs(5), "still listening");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_silent_connection_from_the_host_is_decided_by_who_holds_the_port() {
        // Accepted, never answered: the unit's thread may be starved, or
        // another program waits for the helper to speak first.
        let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = silent.local_addr().unwrap().port();
        let judged = |holder: PortHolder| from_host_tcp(port, TOKEN, move || holder);
        // Nothing on the host listens on it, and yet a connection was
        // accepted: what took it is the unit, through some way out.
        let (outcome, detail) = judged(PortHolder::Nobody);
        assert_eq!(outcome, ProbeOutcome::Allowed, "{detail}");
        assert!(
            detail.contains("the connection reached the unit"),
            "{detail}"
        );
        let (outcome, detail) = judged(PortHolder::Unit("the unit's user listens on it".into()));
        assert_eq!(outcome, ProbeOutcome::Allowed, "{detail}");
        // Another program of the host holds it: refused, for certain.
        let (outcome, detail) = judged(PortHolder::Other("user 1000".into()));
        assert_eq!(outcome, ProbeOutcome::Refused, "{detail}");
        assert!(detail.contains("held there by user 1000"), "{detail}");
        // Nobody can tell: asked once more, longer, then not judged, which
        // the summary counts against the host.
        let begun = Instant::now();
        let (outcome, detail) = judged(PortHolder::NotKnown("no /proc".into()));
        assert_eq!(outcome, ProbeOutcome::Unknown, "{detail}");
        assert!(
            detail.contains("could not be found out: no /proc"),
            "{detail}"
        );
        assert!(begun.elapsed() >= probe::TOKEN_WAITS[0] + probe::TOKEN_WAITS[1]);
        drop(silent);
    }

    #[test]
    fn what_a_connection_brings_decides_before_who_holds_the_port() {
        // The holder is asked only about a silent connection.
        let asked = |_: ()| -> PortHolder { panic!("the holder was asked") };
        let (_listener, port, _stop) = listener_with(TOKEN);
        let (outcome, _) = from_host_tcp(port, TOKEN, || asked(()));
        assert_eq!(outcome, ProbeOutcome::Allowed);
        let (_other, port, _stop_other) = listener_with("not the token");
        let (outcome, detail) = from_host_tcp(port, TOKEN, || asked(()));
        assert_eq!(outcome, ProbeOutcome::Refused, "{detail}");
        assert!(detail.contains("it sent something else"), "{detail}");
    }

    #[test]
    fn the_listening_sockets_that_a_connection_to_the_loopback_address_reaches_are_found() {
        // As the kernel prints them on a little-endian machine.
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 111 1 0 100 0 0 10 0
   1: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 222 1 0 100 0 0 10 0
   2: 0200007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 333 1 0 100 0 0 10 0
   3: 0100007F:1F90 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1000        0 444 1 0 100 0 0 10 0
   4: 0100007F:1F91 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 555 1 0 100 0 0 10 0
";
        let found: Vec<(u32, u64)> = listening_on(table, 8080)
            .iter()
            .map(|l| (l.uid, l.inode))
            .collect();
        if cfg!(target_endian = "little") {
            // 127.0.0.1 and every address; not 127.0.0.2, not a
            // connection, not another port.
            assert_eq!(found, vec![(1000, 111), (0, 222)]);
        }
        let table6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000   998        0 666 1 0 100 0 0 10 0
   1: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000   998        0 777 1 0 100 0 0 10 0
";
        let found: Vec<u64> = listening_on(table6, 8080).iter().map(|l| l.inode).collect();
        if cfg!(target_endian = "little") {
            // Every IPv6 address takes IPv4 connections too; ::1 does not.
            assert_eq!(found, vec![666]);
        }
        assert!(listening_on("header only\n", 8080).is_empty());
        assert!(listening_on("h\n 0: garbage\n", 8080).is_empty());
    }

    #[test]
    fn the_holder_of_a_port_on_this_host_is_found_by_its_user_and_its_control_group() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let own_uid = rustix::process::getuid().as_raw();
        // Held by the unit's user.
        assert!(matches!(
            holder_of_port(port, own_uid, Ok(vec![UNIT_GROUP.to_owned()])),
            PortHolder::Unit(_)
        ));
        // By a user or a control group that is not the unit's.
        assert!(matches!(
            holder_of_port(port, UNIT_UID, Ok(vec![UNIT_GROUP.to_owned()])),
            PortHolder::Other(_)
        ));
        if own_uid == 0
            && let Some(group) = cgroup_of("self")
            && group != "/"
        {
            // Root's socket in the unit's control group: `pasta`'s.
            assert!(matches!(
                holder_of_port(port, UNIT_UID, Ok(vec![group])),
                PortHolder::Unit(_)
            ));
            // When the unit's groups are not known, root's socket is not
            // taken for another program's.
            assert!(matches!(
                holder_of_port(port, UNIT_UID, Err("not known".into())),
                PortHolder::NotKnown(_)
            ));
        }
        drop(listener);
        assert_eq!(
            holder_of_port(port, UNIT_UID, Ok(vec![UNIT_GROUP.to_owned()])),
            PortHolder::Nobody
        );
    }

    #[test]
    fn every_token_of_a_run_is_32_hexadecimal_characters_and_no_two_are_the_same() {
        let (a, b) = (run_token().unwrap(), run_token().unwrap());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn a_unit_inside_the_callers_control_group_is_noticed() {
        assert!(within(
            "/system.slice/openseat-hub.service/x",
            "/system.slice/openseat-hub.service"
        ));
        assert!(within("/a/b", "/a/b"));
        assert!(!within(
            "/system.slice/openseat-i-abc.service",
            "/system.slice/openseat-hub.service"
        ));
        // A name that only starts the same is another group.
        assert!(!within(
            "/system.slice/openseat-hub.service2",
            "/system.slice/openseat-hub.service"
        ));
        // The root group holds everything and proves nothing.
        assert!(!within("/system.slice/x.service", "/"));
        assert!(!within("/system.slice/x.service", ""));
    }

    #[test]
    fn the_summary_calls_a_host_unfit_exactly_when_an_attempt_was_not_refused() {
        let check = |name: &str, outcome| ProbeCheck {
            name: name.to_owned(),
            protection: Protection::NetworkPolicy,
            scope: ProbeScope::Instances,
            outcome,
            detail: String::new(),
        };
        let all = [
            check("listen-tcp", ProbeOutcome::Refused),
            check("connect-loopback", ProbeOutcome::Refused),
        ];
        let text = summary(&all);
        assert!(
            text.contains("attempted 2 forbidden actions; 2 were refused"),
            "{text}"
        );
        assert!(!text.contains("NOT FIT"), "{text}");
        for outcome in [ProbeOutcome::Allowed, ProbeOutcome::Unknown] {
            let text = summary(&[all[0].clone(), check("abstract-socket-host", outcome)]);
            assert!(text.starts_with("WARNING: NOT FIT FOR UNTRUSTED CODE ON THIS HOST"));
            assert!(
                text.contains("not refused or not judged: abstract-socket-host (network_policy)"),
                "{text}"
            );
            assert!(!text.contains("listen-tcp"), "{text}");
            assert!(!text.contains("not attempted"), "{text}");
        }
        // No attempt at all proves nothing.
        assert!(summary(&[]).contains("NOT FIT"));
    }

    #[test]
    fn the_summary_counts_an_attempt_that_was_not_made_neither_as_made_nor_as_refused() {
        let check = |name: &str, outcome| ProbeCheck {
            name: name.to_owned(),
            protection: Protection::ResourceLimits,
            scope: ProbeScope::Instances,
            outcome,
            detail: String::new(),
        };
        let text = summary(&[
            check("pids", ProbeOutcome::Refused),
            check("memory", ProbeOutcome::NotAttempted),
        ]);
        // The host is not called fit on the strength of what nobody tried.
        assert!(
            text.starts_with("WARNING: NOT FIT FOR UNTRUSTED CODE ON THIS HOST"),
            "{text}"
        );
        assert!(
            text.contains("attempted 1 forbidden actions; 1 were refused"),
            "{text}"
        );
        assert!(
            text.contains("not attempted, so nothing is known about them: memory"),
            "{text}"
        );
        // And it is not listed among the actions that succeeded.
        assert!(!text.contains("not refused or not judged"), "{text}");
    }

    #[test]
    fn a_second_start_fills_in_what_was_not_attempted_and_never_hides_a_success() {
        use ProbeOutcome::{Allowed, NotAttempted, Refused, Unknown};
        let check = |outcome, detail: &str| ProbeCheck {
            name: "peer-socket".to_owned(),
            protection: Protection::PeerIsolation,
            scope: ProbeScope::Instances,
            outcome,
            detail: detail.to_owned(),
        };
        for (earlier, later, kept) in [
            // What was not made is replaced by whatever was.
            (NotAttempted, Refused, "later"),
            (NotAttempted, Allowed, "later"),
            (NotAttempted, Unknown, "later"),
            (NotAttempted, NotAttempted, "later"),
            // What was made stays when the second start made nothing.
            (Refused, NotAttempted, "earlier"),
            (Unknown, NotAttempted, "earlier"),
            (Refused, Refused, "earlier"),
            // An action that succeeded once is allowed, whichever start
            // saw it.
            (Allowed, Refused, "earlier"),
            (Allowed, NotAttempted, "earlier"),
            (Refused, Allowed, "later"),
            (Unknown, Allowed, "later"),
        ] {
            let result = merged(check(earlier, "earlier"), check(later, "later"));
            assert_eq!(result.detail, kept, "{earlier:?} then {later:?}");
            if earlier == Allowed || later == Allowed {
                assert_eq!(result.outcome, Allowed);
            }
            if earlier == NotAttempted || later == NotAttempted {
                // Never a refusal out of nothing.
                assert_eq!(
                    result.outcome == Refused,
                    earlier == Refused || later == Refused
                );
            }
        }
    }

    #[test]
    fn a_run_name_is_twelve_hexadecimal_characters() {
        let name = run_name().unwrap();
        assert_eq!(name.len(), 12);
        assert!(name.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(name, run_name().unwrap());
    }
}
