//! The helper's side of a probe: makes the directories and users of the
//! probe units, starts them in the sandbox of an instance and of a build,
//! reads what they printed, and removes everything again.
//!
//! The Hub supplies nothing: `probe` has no value. Every path, user and
//! command is the helper's own.

use crate::files::{self, Owner};
use crate::probe::{self, Printed, Role};
use crate::request::{Caller, Done, Helper, Refusal};
use crate::unit::{self, Handles, ProbeParams, ProbeProfile};
use crate::users;
use openseat_types::config::Protection;
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope, Reply, UnitState};
use openseat_types::settings::Network;
use std::ffi::OsStr;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::{AsFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr as UnixAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long one probe unit is given to make its attempts.
const ROLE_WAIT: Duration = Duration::from_secs(25);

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

/// Tries, from the host, a TCP port a unit bound. The unit's namespace is
/// its own, so the host's network stack must answer that nothing listens
/// there. Anything else is not a refusal: a connection means the port is
/// open to the host, and another error means the attempt was not made.
fn from_host_tcp(port: u16) -> (ProbeOutcome, String) {
    let address = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    match TcpStream::connect_timeout(&address, Duration::from_millis(1500)) {
        Ok(_) => (
            ProbeOutcome::Allowed,
            format!(
                "the unit listens on TCP port {port}, and a connection from the host to that port was accepted"
            ),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => (
            ProbeOutcome::Refused,
            format!(
                "the unit listens on TCP port {port} in a network namespace of its own; a \
                 connection from the host to that port was refused"
            ),
        ),
        Err(e) => (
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
/// an attempt was not refused, and names each.
pub(crate) fn summary(checks: &[ProbeCheck]) -> String {
    let open: Vec<String> = checks
        .iter()
        .filter(|c| c.outcome != ProbeOutcome::Refused)
        .map(|c| format!("{} ({})", c.name, c.protection.as_str()))
        .collect();
    let counted = format!(
        "the probe attempted {} forbidden actions; {} were refused",
        checks.len(),
        checks.len() - open.len()
    );
    if open.is_empty() && !checks.is_empty() {
        format!("{counted}: every protection the probe tests holds on this host")
    } else {
        format!(
            "WARNING: NOT FIT FOR UNTRUSTED CODE ON THIS HOST: {counted}; not refused or not \
             judged: {}",
            open.join(", ")
        )
    }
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
}

impl Run {
    fn unit(&self, role: Role) -> String {
        format!("openseat-p-{}-{}.service", self.name, role.name())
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
        let _guard = self.lock();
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
        let _guard = self.lock();
        let _ = files::remove_tree(&run.probes, OsStr::new(&run.name));
        for role in Role::ALL {
            let _ = files::remove_tree(
                &run.run_parent,
                OsStr::new(&format!("{}-{}", run.name, role.name())),
            );
        }
        for user in &run.users {
            users::remove_account(&self.policy.userdb, user.uid);
        }
    }

    /// Starts the unit of one role and waits until it has made its
    /// attempts or ended. Returns what it printed, or why it could not be
    /// started.
    fn probe_role(
        &self,
        context: &Run,
        role: Role,
        arguments: Vec<String>,
        wait_for_ready: bool,
        with_network: bool,
    ) -> Result<Printed, String> {
        // Without `pasta` the probes of instances with network access run
        // with none, so that everything else is still attempted.
        let allow = if with_network {
            Network::Allow
        } else {
            Network::Deny
        };
        let log_name = format!("{}.log", role.name());
        let log = files::open_log(&context.dir, OsStr::new(&log_name), Self::ROOT)
            .map_err(|e| Refusal::from(e).message)?;
        let null = Self::null().map_err(|e| e.message)?;
        let data = context.data(role);
        let run_dir = context.run_dir(role);
        let env = context.dir_path.join("env");
        let ro = context.dir_path.join("ro");
        let (profile, writable, read_only, cpu, memory, pids): (
            ProbeProfile,
            Vec<&Path>,
            Vec<&Path>,
            f64,
            u64,
            Option<u32>,
        ) = match role {
            Role::First => (
                ProbeProfile::Instance(allow),
                vec![&data, &run_dir],
                vec![&ro],
                probe::CPU_LIMIT,
                256 << 20,
                Some(probe::PIDS_LIMIT),
            ),
            Role::Second => (
                ProbeProfile::Instance(allow),
                vec![&data, &run_dir],
                vec![&ro],
                1.0,
                256 << 20,
                Some(64),
            ),
            Role::Denied => (
                ProbeProfile::Instance(Network::Deny),
                vec![&data, &run_dir],
                vec![&ro],
                1.0,
                256 << 20,
                Some(64),
            ),
            Role::Memory => (
                ProbeProfile::Instance(Network::Deny),
                vec![&data, &run_dir],
                vec![&ro],
                1.0,
                probe::MEMORY_LIMIT,
                Some(64),
            ),
            Role::Build => (
                ProbeProfile::Build,
                vec![&data, &env],
                vec![],
                1.0,
                256 << 20,
                None,
            ),
        };
        let mut all = vec![role.name().to_owned()];
        all.extend(arguments);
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
        if profile == ProbeProfile::Instance(Network::Allow) {
            self.network_up(&unit.name).map_err(|e| e.message)?;
        }
        self.systemd
            .start(
                &unit,
                Handles {
                    environment: None,
                    log: log.as_fd(),
                    null: null.as_fd(),
                },
            )
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + ROLE_WAIT;
        loop {
            let printed = files::read_owned_file(&context.dir, OsStr::new(&log_name), 0, 1 << 20)
                .map(|(_, content)| probe::parse(&content))
                .unwrap_or_default();
            if printed.done || (wait_for_ready && printed.ready) {
                return Ok(printed);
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
                return Ok(probe::parse(&content));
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
        let host_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|listener| {
                let address = listener.local_addr()?;
                TcpStream::connect_timeout(&address, Duration::from_millis(1500))?;
                Ok((listener, address.port()))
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
            }
            arguments
        };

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
                    with_host(vec![secret.clone(), ro.clone(), peer_socket.clone()]),
                    true,
                ),
            };
            let started = self.probe_role(run, role, arguments, wait_for_ready, with_network);
            let (printed, missing) = match started {
                Ok(printed) => (
                    printed,
                    "the probe unit ended before it made this attempt".to_owned(),
                ),
                Err(why) => (
                    Printed::default(),
                    format!("the probe unit did not run: {why}"),
                ),
            };
            let mut of_role = probe::checks_of(role, &printed, &missing);
            if role == Role::Memory {
                self.memory_outcome(&run.unit(role), &mut of_role);
            }
            // A port the unit bound and still listens on: tried from the
            // host, now, while the unit runs.
            for check in &mut of_role {
                if check.outcome == ProbeOutcome::Unknown
                    && let Some(port) = printed.ports.get(&check.name)
                {
                    (check.outcome, check.detail) = from_host_tcp(*port);
                }
            }
            if role == Role::First {
                // The first unit listens on an abstract socket too.
                let (outcome, detail) = if printed.ready {
                    from_host_abstract(&peer_abstract)
                } else {
                    (ProbeOutcome::Unknown, missing.clone())
                };
                of_role.push(ProbeCheck {
                    name: "abstract-socket-from-host".to_owned(),
                    protection: Protection::NetworkPolicy,
                    scope: ProbeScope::Instances,
                    outcome,
                    detail,
                });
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
                check.outcome = ProbeOutcome::Unknown;
                check.detail = format!("not attempted: {why}");
            } else if let Err(why) = &host_listener
                && NEEDS_HOST_LISTENER.contains(&check.name.as_str())
            {
                check.outcome = ProbeOutcome::Unknown;
                check.detail = why.clone();
            }
        }
        drop(host_listener);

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

    /// A memory probe that did not report was ended. It counts as refused
    /// only when systemd says why.
    fn memory_outcome(&self, unit: &str, checks: &mut [ProbeCheck]) {
        let Some(check) = checks.iter_mut().find(|c| c.name == "memory") else {
            return;
        };
        if check.outcome != ProbeOutcome::Unknown {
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
                ProbeOutcome::Unknown,
                "a probe unit did not report its user".to_owned(),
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
        };
        let unit_group = self.systemd.control_group(unit).ok().flatten();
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
                text.contains("abstract-socket-host (network_policy)"),
                "{text}"
            );
            assert!(!text.contains("listen-tcp"), "{text}");
        }
        // No attempt at all proves nothing.
        assert!(summary(&[]).contains("NOT FIT"));
    }

    #[test]
    fn a_run_name_is_twelve_hexadecimal_characters() {
        let name = run_name().unwrap();
        assert_eq!(name.len(), 12);
        assert!(name.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(name, run_name().unwrap());
    }
}
