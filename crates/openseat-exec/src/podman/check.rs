//! The checks of the kind's start, in order (C71 with C100's versions,
//! C106, C115; section 12 of the review of 4.3-E), each with its message.
//! Run at every establishment and by `check`; a refusal is
//! `backend.runtime_refused` and the backend starts nothing; a socket that
//! does not answer is `backend.runtime_unavailable` and the protections
//! stay `Pending`.
//!
//! 1.  The socket's directory: under `/run`, named `openseat-…`, the
//!     runtime user's and the Hub's group, no bits for others, no
//!     access-control list; `/run` and `/` root's and not writable by
//!     others.
//! 2.  The socket opened without following a link, a socket of the
//!     runtime user; its peer (`SO_PEERCRED`) the runtime user, neither 0
//!     nor the Hub's user. The peer's start time is kept: when it changes,
//!     the user manager restarted (C97).
//! 3.  The runtime root: a tmpfs of its own (`check_run_root_mount`), a
//!     warning without user quotas, nothing mounted below it.
//! 4.  Each directory of `TREE_MODES` and their parents (`trees::check`),
//!     and the trees the Hub writes not read-only for it
//!     ([`check_writable`], C134(1)).
//! 5.  The set-up's record (its version, 1 or 2: [`accept_setup`]),
//!     `containers.conf` and the mounts file root's, 0644, in a directory
//!     only root may change; the mounts file empty.
//! 6.  The runtime user: not in the Hub's group, no supplementary groups,
//!     alone in its group; warnings for other members of the Hub's group
//!     and for `cron` and `at`.
//! 7.  `_ping`, `info` and `version`: rootless, cgroup v2, the systemd
//!     cgroup manager, the controllers `cpu`, `memory` and `pids`, swap
//!     accounting in the runtime user's slice (refused without it,
//!     C134(7)), an id mapping that covers 1 to 65,536, no
//!     enforcing SELinux, Podman 4.9.x or exactly `accept_version` (with a
//!     warning), the OCI runtime under `/usr/bin` (a warning).
//! 8.  `/proc` mounted with `hidepid`: a warning (C97). Which sources of
//!     liveness the kind uses is decided with a live probe container at
//!     establishment ([`crate::podman::lifetime`], C134(1)).
//! 9.  The seccomp filter: root's, 0644, and meaning what it must
//!     ([`host::check_seccomp`]).
//!
//! What needs a container (the canary of `containers.conf`, the exact
//! mounts, the service's limits, each protection) is establishment's
//! (`establish`).
//!
//! Whether the host has volumes is asked apart ([`volumes`]): what is
//! missing for them refuses nothing else (DL-18, DL-19).

use crate::connect::Owner;
use crate::podman::api::{self, ApiError, Client, Info};
use crate::podman::host;
use crate::podman::netrules::{self, Show};
use crate::podman::trees::{self, Ids};
use openseat_types::config::PodmanConfig;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::podman::{
    CONTAINERS_CONF, HUB_GROUP, MOUNTS_FILE, OLDEST_SETUP_VERSION, PRINT_SETUP, Party, RUN_ROOT,
    SECCOMP_PATH, SETUP_FILE, SETUP_VERSION, TESTED_VERSION, TREE_MODES, Trees,
    VOLUMES_SETUP_VERSION, check_run_root_mount, socket_dir, volumes_root_in,
};
use openseat_types::shared::volumes::Looks;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The tested line of Podman (C100): 4.9.x.
pub const TESTED_LINE: &str = "4.9.";

/// Where the kind reads its host. [`Host::installed`] is the host's; tests
/// give their own roots, and then root's files and the Hub's trees are
/// their own user's.
#[derive(Clone)]
pub struct Host {
    pub trees: Trees,
    pub run_root: PathBuf,
    /// The Hub's user and group: this process's.
    pub hub: (u32, u32),
    /// The runtime user and group, when given; read from `passwd` else.
    pub runtime: Option<(u32, u32)>,
    /// Root's files and directories are checked as root's (a host). Off in
    /// tests, which cannot make root's files: their own user's stand in.
    pub as_installed: bool,
    pub passwd: PathBuf,
    pub group: PathBuf,
    /// `/etc`, where `cron.allow` and the others are.
    pub etc: PathBuf,
    pub setup_file: PathBuf,
    pub containers_conf: PathBuf,
    pub mounts_file: PathBuf,
    pub seccomp: PathBuf,
    pub mountinfo: PathBuf,
    pub meminfo: PathBuf,
    /// `/proc`, for conmon's and the peer's entries.
    pub proc_root: PathBuf,
    /// `/sys/fs/cgroup`, for the scopes and swap accounting.
    pub cgroup_root: PathBuf,
    /// `/sys/fs/selinux/enforce`.
    pub selinux_enforce: PathBuf,
    /// `/proc/net/route`: the gateways an allowed network's probe tries.
    pub route: PathBuf,
    /// `/proc/net/if_inet6`: there when the host has IPv6.
    pub if_inet6: PathBuf,
    /// `/proc/sys/kernel/random/boot_id`: part of the user manager's
    /// start in the record's key (C134(5)).
    pub boot_id: PathBuf,
    pub show: Show,
    /// `kill(pid, 0)`: one of the sources of liveness (C134(1)).
    pub signal: crate::podman::lifetime::Signal,
    pub addresses: Arc<dyn Fn() -> Result<Vec<IpAddr>, String> + Send + Sync>,
    /// Opens the allowed network's probe's listener on an address of the
    /// host (C137(1)).
    pub listen: crate::podman::establish::Listen,
    /// How long a start waits, while the sources of liveness are
    /// untried, for the start that tests them (C151(2)).
    pub gate_wait: std::time::Duration,
    /// How long a container whose conmon process or cgroup Podman does
    /// not name yet is asked again before its test decides nothing.
    pub proofs_wait: std::time::Duration,
    /// How long a measure, and how long a removal of a volume waits for the
    /// one that walks through another.
    pub walk_waits: (std::time::Duration, std::time::Duration),
    /// What looks at the directory of the volumes.
    pub looks: Looks,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("trees", &self.trees)
            .field("as_installed", &self.as_installed)
            .finish_non_exhaustive()
    }
}

impl Host {
    /// The host as installed.
    pub fn installed() -> Host {
        Host {
            trees: Trees::default(),
            run_root: PathBuf::from(RUN_ROOT),
            hub: (
                rustix::process::geteuid().as_raw(),
                rustix::process::getegid().as_raw(),
            ),
            runtime: None,
            as_installed: true,
            passwd: "/etc/passwd".into(),
            group: "/etc/group".into(),
            etc: "/etc".into(),
            setup_file: SETUP_FILE.into(),
            containers_conf: CONTAINERS_CONF.into(),
            mounts_file: MOUNTS_FILE.into(),
            seccomp: SECCOMP_PATH.into(),
            mountinfo: "/proc/self/mountinfo".into(),
            meminfo: "/proc/meminfo".into(),
            proc_root: "/proc".into(),
            cgroup_root: "/sys/fs/cgroup".into(),
            selinux_enforce: "/sys/fs/selinux/enforce".into(),
            route: "/proc/net/route".into(),
            if_inet6: "/proc/net/if_inet6".into(),
            boot_id: "/proc/sys/kernel/random/boot_id".into(),
            show: netrules::systemctl(),
            signal: crate::podman::lifetime::kill_zero(),
            addresses: Arc::new(host::host_addresses),
            gate_wait: crate::podman::GATE_WAIT,
            proofs_wait: crate::podman::kind::PROOFS_WAIT,
            walk_waits: crate::podman::kind::volumes::WALK_WAITS,
            looks: Looks::of_process(),
            listen: Arc::new(|a| std::net::TcpListener::bind(std::net::SocketAddr::new(a, 0))),
        }
    }
}

/// Why the checks did not pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The socket does not answer: `backend.runtime_unavailable`.
    Unavailable(String),
    /// Something is not as the kind needs it: `backend.runtime_refused`.
    Refused(String),
}

impl Refusal {
    pub fn to_error(&self, backend: &str) -> Error {
        match self {
            Refusal::Unavailable(why) => Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                format!(
                    "the backend `{backend}` cannot reach Podman: {why}. Its protections stay \
                     pending, and nothing starts on it until it answers"
                ),
            ),
            Refusal::Refused(why) => Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!("the backend `{backend}` refuses its runtime and starts nothing: {why}"),
            ),
        }
    }
}

/// What the checks found, when they passed.
#[derive(Clone, Debug)]
pub struct Checked {
    pub client: Client,
    pub info: Info,
    pub runtime: (u32, u32),
    /// The peer's process id and start time (clock ticks since boot);
    /// `None` when `/proc` does not show it.
    pub peer: (i32, Option<u64>),
    pub setup_version: u32,
    pub warnings: Vec<String>,
}

/// The peer's user as C71 wants it.
pub fn judge_peer(peer: u32, runtime: u32, hub: u32) -> Result<(), String> {
    if peer == 0 {
        return Err("the socket is served by root (uid 0), not by the runtime user".into());
    }
    if peer == hub {
        return Err(format!(
            "the socket is served by the Hub's own user (uid {hub}), not by the runtime user"
        ));
    }
    if peer != runtime {
        return Err(format!(
            "the socket is served by uid {peer}, not by the runtime user (uid {runtime})"
        ));
    }
    Ok(())
}

/// The checks of `info` (step 7). `selinux_enforcing` from the host.
pub fn check_info(
    info: &Info,
    accept_version: Option<&str>,
    selinux_enforcing: bool,
    swap_accounting: bool,
) -> host::Found {
    let mut found = host::Found::default();
    let h = &info.host;
    let mut refuse = |why: String| found.refusals.push(why);
    if h.security.rootless != Some(true) {
        refuse("Podman does not run rootless".into());
    }
    if h.cgroup_version != "v2" {
        refuse(format!(
            "the cgroup version is `{}`, not v2",
            h.cgroup_version
        ));
    }
    if h.cgroup_manager != "systemd" {
        refuse(format!(
            "the cgroup manager is `{}`, not systemd",
            h.cgroup_manager
        ));
    }
    for controller in ["cpu", "memory", "pids"] {
        if !h.cgroup_controllers.iter().any(|c| c == controller) {
            refuse(format!(
                "the controller `{controller}` is not delegated to the runtime user's manager \
                 (the set-up's `Delegate=` drop-in)"
            ));
        }
    }
    if !crate::podman::ids::covers(&h.id_mappings.uidmap, 1, 65_536)
        || !crate::podman::ids::covers(&h.id_mappings.gidmap, 1, 65_536)
    {
        refuse(
            "the runtime user's id mapping does not cover the container ids 1 to 65536 \
             (its /etc/subuid and /etc/subgid ranges)"
                .into(),
        );
    }
    if h.security.selinux_enabled == Some(true) && selinux_enforcing {
        refuse("SELinux is enforcing, which this stage does not support".into());
    }
    let version = info.version.version.as_str();
    if !version.starts_with(TESTED_LINE) {
        if accept_version == Some(version) {
            found.warnings.push(format!(
                "Podman {version} is outside the tested versions ({TESTED_LINE}x, tested as \
                 {TESTED_VERSION}) and is accepted by `accept_version`: the protections are \
                 established as usual, but nothing of this version was tried by the project"
            ));
        } else {
            found.refusals.push(format!(
                "Podman {version} is outside the tested versions ({TESTED_LINE}x, tested as \
                 {TESTED_VERSION}); name it exactly in `[backends.podman] accept_version` to \
                 use it anyway"
            ));
        }
    }
    if !h.oci_runtime.path.starts_with("/usr/bin/") {
        found.warnings.push(format!(
            "the OCI runtime is {}, not under /usr/bin: AppArmor's profiles that let user \
             namespaces work are for the packaged paths",
            h.oci_runtime.path
        ));
    }
    // C116(4), C134(7): refused, as a memory limit that does not cover
    // swap is not a limit.
    if !swap_accounting {
        found.refusals.push(
            "the kernel does not account swap to the runtime user's cgroups (no \
             memory.swap.max in its slice): the memory limit would not cover swap. Boot with \
             swap accounting on (the kernel's `swapaccount=1`, the default since Linux 5.8) and \
             give the runtime user's slice the memory controller (the set-up's `Delegate=` \
             drop-in)"
                .into(),
        );
    }
    found
}

/// Root's file of the set-up (or the test's own user's).
fn read_setup_file(host: &Host, path: &Path) -> Result<String, Refusal> {
    if host.as_installed {
        host::read_root_file(path, 0o644).map_err(Refusal::Refused)
    } else {
        std::fs::read_to_string(path)
            .map_err(|e| Refusal::Refused(format!("cannot read {}: {e}", path.display())))
    }
}

/// The version of the set-up on this host, from its record.
fn read_setup_version(host: &Host) -> Result<u32, Refusal> {
    let setup = read_setup_file(host, &host.setup_file)?;
    host::setup_version(&setup).map_err(Refusal::Refused)
}

/// Whether this Hub works with a set-up of `version` (DL-18): with every
/// one from [`OLDEST_SETUP_VERSION`] to its own. A newer one is a later
/// release's, of which this one knows nothing.
pub fn accept_setup(version: u32) -> Result<(), String> {
    if version < OLDEST_SETUP_VERSION {
        return Err(format!(
            "the set-up on this host is of version {version}, and this Hub needs version \
             {SETUP_VERSION}: print it again (`{PRINT_SETUP}`) and run it"
        ));
    }
    if version > SETUP_VERSION {
        return Err(format!(
            "the set-up on this host is of version {version}, from a newer release, and this Hub \
             knows none after version {SETUP_VERSION}: run the newer release, or print this \
             one's set-up (`{PRINT_SETUP}`) and run it"
        ));
    }
    Ok(())
}

/// The runtime user's ids: given, or from `passwd`.
fn runtime_ids(host: &Host, passwd: &str, user: &str) -> Result<(u32, u32), String> {
    if let Some(ids) = host.runtime {
        return Ok(ids);
    }
    match (
        host::uid_in_passwd(passwd, user),
        host::gid_in_passwd(passwd, user),
    ) {
        (Some(uid), Some(gid)) => Ok((uid, gid)),
        _ => Err(format!(
            "there is no user {user} in {}; run the set-up (openseat-hub containers setup \
             --print)",
            host.passwd.display()
        )),
    }
}

/// Where a `podman` entry's volumes are on a host that has them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volumes {
    /// `<volumes_dir>/podman/<backend>`: the runtime user's, 0700, on no
    /// path with a link.
    pub root: PathBuf,
    /// The container-side ids a volume's group is one of, first and last.
    pub gids: (u32, u32),
}

/// What the configuration says of an entry's volumes.
#[derive(Clone, Debug)]
pub struct VolumesWanted {
    /// The name of the entry.
    pub backend: String,
    pub data_dir: PathBuf,
    pub keys_dir: PathBuf,
    /// `storage.volumes_dir`, or the default in its place.
    pub volumes_dir: PathBuf,
}

/// Whether the host has volumes for the entry, and where (GX-27). `Err`
/// says why not and what to do, for `volume.unsupported`, for `check` and
/// for the note of the backend: the set-up is of version 1 (DL-18),
/// `storage.volumes_dir` is in the Hub's own directories (DL-19), its
/// range of groups meets another, or the directory is not as the set-up
/// makes it. Nothing else of the backend depends on it. Looks at the host
/// anew, so that a set-up run since counts at once.
pub async fn volumes(
    host: &Host,
    settings: &PodmanConfig,
    wanted: &VolumesWanted,
) -> Result<Volumes, String> {
    let version = read_setup_version(host).map_err(|refusal| match refusal {
        Refusal::Unavailable(why) | Refusal::Refused(why) => why,
    })?;
    accept_setup(version)?;
    let configured = volumes_root_in(
        &wanted.data_dir,
        &wanted.keys_dir,
        &wanted.volumes_dir,
        &settings.socket,
        &wanted.backend,
    )
    .and_then(|root| {
        let gids = settings.volume_group_ids()?;
        Ok(Volumes { root, gids })
    });
    if version < VOLUMES_SETUP_VERSION {
        let first = match &configured {
            Ok(_) => String::new(),
            // The command is said once, below.
            Err(why) => format!(
                " Before that: {}",
                why.replace(&format!(" (`{PRINT_SETUP}`)"), "")
            ),
        };
        return Err(format!(
            "the set-up on this host is of version {version}, which has no volumes; everything \
             else works as before. For volumes, print the set-up again with `{PRINT_SETUP}`, read \
             it, and run it as root with `bash podman-setup.sh`: apps that run go on.{first}"
        ));
    }
    let found = configured?;
    let passwd = std::fs::read_to_string(&host.passwd)
        .map_err(|e| format!("cannot read {}: {e}", host.passwd.display()))?;
    let (runtime, _) = runtime_ids(host, &passwd, &settings.runtime_user)?;
    // The directory may be on a file system that does not answer: threads
    // of its own, so that nothing else waits for it.
    let (root, wanted, socket) = (found.root.clone(), wanted.clone(), settings.socket.clone());
    host.looks
        .look(move || Ok(check_volumes_root(&root, runtime, &wanted, &socket)))
        .await
        .map_err(|e| format!("{} cannot be looked at: {e}", found.root.display()))??;
    Ok(found)
}

/// The directory of an entry's volumes is as the set-up makes it, and on
/// this host too apart from the Hub's directories.
fn check_volumes_root(
    root: &Path,
    runtime: u32,
    wanted: &VolumesWanted,
    socket: &Path,
) -> Result<(), String> {
    use rustix::fs::{AtFlags, CWD, FileType, StatxFlags};
    let shown = root.display();
    host::volumes_apart(
        root,
        &wanted.volumes_dir,
        [&wanted.data_dir, &wanted.keys_dir],
        socket,
    )?;
    let real = host::resolved(root)?;
    if real != root {
        return Err(format!(
            "the path {shown} leads through a link to {}; name the directory itself in \
             `storage.volumes_dir`, with no link in its path",
            real.display()
        ));
    }
    let again = format!("print the set-up again (`{PRINT_SETUP}`) and run it");
    // Asked of the file system, not of what the kernel remembers of it: the
    // server of an NFS file system that is gone must be found here, and not
    // by Podman, which can then stand still for every container.
    let forced = AtFlags::STATX_FORCE_SYNC | AtFlags::SYMLINK_NOFOLLOW;
    let found = match rustix::fs::statx(CWD, root, forced, StatxFlags::BASIC_STATS) {
        Ok(found) => found,
        Err(rustix::io::Errno::NOENT) => {
            return Err(format!(
                "the directory of the volumes, {shown}, is not there; {again}"
            ));
        }
        Err(e) => {
            return Err(format!(
                "the directory of the volumes, {shown}, cannot be looked at ({e}): the Hub's user \
                 and Podman's must be able to pass each directory on the way to it (`chmod o+x`)"
            ));
        }
    };
    let mode = u32::from(found.stx_mode);
    if FileType::from_raw_mode(mode) != FileType::Directory {
        return Err(format!(
            "{shown} is not a directory; move it away, then {again}"
        ));
    }
    if found.stx_uid != runtime {
        return Err(format!(
            "{shown} belongs to the user id {}, not to Podman's user (id {runtime}); {again}",
            found.stx_uid
        ));
    }
    // A set-group-ID bit comes from the directory above and does no harm.
    if mode & 0o777 != 0o700 {
        return Err(format!(
            "{shown} has the mode {:04o}, and must have mode 0700; {again}",
            mode & 0o7777
        ));
    }
    Ok(())
}

/// Runs the checks in order. `stored` are the container-side ids the
/// records hold, checked against the ranges last (C125(2)).
pub async fn run(host: &Host, settings: &PodmanConfig) -> Result<Checked, Refusal> {
    let mut warnings = Vec::new();
    // 1. The socket's directory.
    let passwd = std::fs::read_to_string(&host.passwd)
        .map_err(|e| Refusal::Refused(format!("cannot read {}: {e}", host.passwd.display())))?;
    let group = std::fs::read_to_string(&host.group)
        .map_err(|e| Refusal::Refused(format!("cannot read {}: {e}", host.group.display())))?;
    let runtime = runtime_ids(host, &passwd, &settings.runtime_user).map_err(Refusal::Refused)?;
    let dir = socket_dir(&settings.socket);
    let name = settings
        .socket
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Refusal::Refused("the socket has no file name".into()))?
        .to_owned();
    let dir_facts = match host::facts(dir) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Refusal::Unavailable(format!(
                "the socket's directory {} is not there: is the runtime user's podman.socket \
                 enabled (the set-up)?",
                dir.display()
            )));
        }
        Err(e) => {
            return Err(Refusal::Refused(format!(
                "cannot look at {}: {e}",
                dir.display()
            )));
        }
    };
    host::check_socket_dir(dir, &dir_facts, runtime.0, host.hub.1).map_err(Refusal::Refused)?;
    if host.as_installed {
        host::check_socket_parents(dir).map_err(Refusal::Refused)?;
    }
    // 2. The socket and its peer.
    let stream = match crate::connect::connect(dir, &name, Owner::Uid(runtime.0)).await {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Err(Refusal::Unavailable(format!(
                "nothing answers at {}: {e}",
                settings.socket.display()
            )));
        }
        Err(e) => return Err(Refusal::Refused(e.to_string())),
    };
    let cred = rustix::net::sockopt::socket_peercred(&stream)
        .map_err(|e| Refusal::Refused(format!("cannot read the socket's peer: {e}")))?;
    drop(stream);
    judge_peer(cred.uid.as_raw(), runtime.0, host.hub.0).map_err(Refusal::Refused)?;
    let pid = cred.pid.as_raw_nonzero().get();
    let peer = (
        pid,
        crate::podman::lifetime::read_process(&host.proc_root, i64::from(pid), None)
            .map(|seen| seen.start_time),
    );
    // 3. The runtime root.
    if host.as_installed {
        let mountinfo = std::fs::read(&host.mountinfo).map_err(|e| {
            Refusal::Refused(format!("cannot read {}: {e}", host.mountinfo.display()))
        })?;
        let meminfo = std::fs::read_to_string(&host.meminfo).map_err(|e| {
            Refusal::Refused(format!("cannot read {}: {e}", host.meminfo.display()))
        })?;
        let mount =
            check_run_root_mount(&mountinfo, &meminfo, &host.run_root).map_err(Refusal::Refused)?;
        if !mount.user_quota {
            warnings.push(format!(
                "{} has no user quotas: one space can fill it for the others",
                host.run_root.display()
            ));
        }
    }
    let mountinfo = std::fs::read(&host.mountinfo).unwrap_or_default();
    let below = host::mounted_below(&mountinfo, &host.run_root);
    if !below.is_empty() {
        let shown: Vec<String> = below.iter().map(|p| p.display().to_string()).collect();
        return Err(Refusal::Refused(format!(
            "something is mounted below {}: {}",
            host.run_root.display(),
            shown.join(", ")
        )));
    }
    // 4. The trees.
    // A test cannot make files of another user than its own: its trees
    // are its own user's, while `host.hub` keeps another uid apart for the
    // peer's check (step 2).
    let ids = Ids {
        hub: if host.as_installed {
            host.hub
        } else {
            (rustix::process::geteuid().as_raw(), host.hub.1)
        },
        runtime,
    };
    let mut refusals = if host.as_installed {
        trees::check(&host.trees, dir, &ids)
    } else {
        // Root's directories are the test's own: those entries are not
        // checked for their owner.
        let root_paths: Vec<PathBuf> = TREE_MODES
            .iter()
            .filter(|(_, owner, _, _)| *owner == Party::Root)
            .map(|(path, ..)| moved(path, &host.trees, dir))
            .collect();
        trees::check_paths(&host.trees, dir, &ids)
            .into_iter()
            .filter(|r| !root_paths.contains(&r.path) || !r.reason.starts_with("belongs to"))
            .collect()
    };
    if let Some(first) = refusals.drain(..).next() {
        return Err(Refusal::Refused(format!(
            "{first}; the set-up makes it so (openseat-hub containers setup --print)"
        )));
    }
    // The Hub writes its two roots (C134(1)): a unit that leaves them
    // read-only (`ProtectSystem=strict` without the set-up's
    // `ReadWritePaths=`) would fail every start.
    check_writable(host).map_err(Refusal::Refused)?;
    // 5. The set-up's files.
    let setup_version = read_setup_version(host)?;
    accept_setup(setup_version).map_err(Refusal::Refused)?;
    read_setup_file(host, &host.containers_conf)?;
    let mounts = read_setup_file(host, &host.mounts_file)?;
    host::check_mounts_file(&mounts).map_err(Refusal::Refused)?;
    // 6. The runtime user.
    let found = host::check_runtime_groups(&passwd, &group, &settings.runtime_user, HUB_GROUP);
    if let Some(first) = found.refusals.first() {
        return Err(Refusal::Refused(first.clone()));
    }
    warnings.extend(found.warnings);
    warnings.extend(host::job_warnings(&host.etc, &settings.runtime_user));
    // 7. The service.
    let client = Client::new(
        api::socket_connector(dir.to_path_buf(), name, Owner::Uid(runtime.0)),
        Duration::from_millis(settings.api_timeout.as_millis()),
    );
    let answered = |e: ApiError| match e {
        ApiError::Unavailable(_) | ApiError::Timeout { .. } => Refusal::Unavailable(e.to_string()),
        e => Refusal::Refused(format!("Podman's answer is not one the kind reads: {e}")),
    };
    client.ping().await.map_err(answered)?;
    let info = client.info().await.map_err(answered)?;
    client.version().await.map_err(answered)?;
    let enforcing = std::fs::read_to_string(&host.selinux_enforce).is_ok_and(|t| t.trim() == "1");
    // The runtime user's own slice, not `user.slice` (C134(7)).
    let swap = host
        .cgroup_root
        .join("user.slice")
        .join(format!("user-{}.slice", runtime.0))
        .join("memory.swap.max")
        .exists();
    let found = check_info(&info, settings.accept_version.as_deref(), enforcing, swap);
    if let Some(first) = found.refusals.first() {
        return Err(Refusal::Refused(first.clone()));
    }
    warnings.extend(found.warnings);
    // 8. /proc.
    if host::proc_hides_pids(&mountinfo) {
        warnings.push(
            "/proc hides other users' processes (hidepid): the Hub cannot read conmon's entry, \
             and decides an instance's loss only from the sources the establishment saw work \
             (kill(pid, 0) and the container's cgroup)"
                .into(),
        );
    }
    // 9. The seccomp filter.
    let filter = read_setup_file(host, &host.seccomp)?;
    host::check_seccomp(&filter).map_err(Refusal::Refused)?;
    Ok(Checked {
        client,
        info,
        runtime,
        peer,
        setup_version,
        warnings,
    })
}

/// The directories of the kind's two roots the Hub writes in, each on a
/// file system the Hub's mount namespace lets it write: `EROFS` from
/// `access(W_OK)` names the unit's setting that is missing.
pub fn check_writable(host: &Host) -> Result<(), String> {
    for dir in [
        &host.trees.run_i,
        &host.trees.run_h,
        &host.trees.logs,
        &host.trees.transfer,
    ] {
        let written = rustix::fs::access(dir, rustix::fs::Access::WRITE_OK);
        if let Err(e) = written
            && e != rustix::io::Errno::ROFS
        {
            // Any other refusal fails now too, not at the first start
            // (D4 of the second review of 4.3-F).
            return Err(format!(
                "the Hub cannot write {}: {e}; the set-up gives it the podman kind's trees \
                 (`openseat-hub containers setup`)",
                dir.display()
            ));
        }
        if let Err(rustix::io::Errno::ROFS) = written {
            return Err(format!(
                "{} is read-only for the Hub: its unit does not let it write the podman kind's \
                 trees (`ProtectSystem=strict` without `ReadWritePaths=-{} -{}`, which the \
                 packaged openseat-hub.service has; a local drop-in or copy of the unit drops \
                 them)",
                dir.display(),
                openseat_types::podman::RUN_ROOT,
                openseat_types::podman::DATA_ROOT
            ));
        }
    }
    Ok(())
}

/// An entry of `TREE_MODES` under the host's roots.
fn moved(path: &str, trees: &Trees, socket_dir: &Path) -> PathBuf {
    use openseat_types::podman::{DATA_ROOT, SOCKET_DIR};
    let data_root = trees.data.parent().unwrap_or(Path::new(DATA_ROOT));
    let run_root = trees.run_i.parent().unwrap_or(Path::new(RUN_ROOT));
    if path == SOCKET_DIR {
        return socket_dir.to_path_buf();
    }
    for (root, now) in [(DATA_ROOT, data_root), (RUN_ROOT, run_root)] {
        if let Some(rest) = path.strip_prefix(root) {
            return now.join(rest.trim_start_matches('/'));
        }
    }
    PathBuf::from(path)
}

/// How long a check of the socket may take: the API's own limits bound
/// the rest.
pub const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use super::*;

    /// [D4 of the second review of 4.3-F] A tree the Hub cannot write
    /// refuses the backend at its start, whatever the kernel's answer, not
    /// only a read-only file system. Mutation caught: only `EROFS` refused.
    #[test]
    fn a_tree_the_hub_cannot_write_is_refused() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let mut host = Host::installed();
        host.trees = Trees::at(&root.path().join("d"), &root.path().join("r"));
        for dir in [
            &host.trees.run_i,
            &host.trees.run_h,
            &host.trees.logs,
            &host.trees.transfer,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        check_writable(&host).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&host.trees.logs, std::fs::Permissions::from_mode(0o500)).unwrap();
        let e = check_writable(&host).unwrap_err();
        assert!(e.contains("cannot write"), "{e}");
        std::fs::remove_dir(&host.trees.transfer).unwrap();
        assert!(check_writable(&host).is_err());
    }

    #[test]
    fn the_peer_is_the_runtime_user_and_neither_root_nor_the_hub() {
        assert!(judge_peer(991, 991, 990).is_ok());
        assert!(judge_peer(0, 0, 990).unwrap_err().contains("root"));
        assert!(
            judge_peer(990, 990, 990)
                .unwrap_err()
                .contains("Hub's own user")
        );
        assert!(judge_peer(5, 991, 990).unwrap_err().contains("uid 5"));
    }

    fn info() -> Info {
        let text = include_str!("../../tests/fixtures/podman/4.9.3/info.json");
        let v: serde_json::Value = serde_json::from_str(text).unwrap();
        serde_json::from_value(v["response"]["body"].clone()).unwrap()
    }

    /// DL-18. Mutation caught: the version compared for equality again.
    #[test]
    fn a_host_of_set_up_1_keeps_working() {
        assert_eq!(accept_setup(1), Ok(()));
        assert_eq!(accept_setup(2), Ok(()));
        let old = accept_setup(0).unwrap_err();
        assert!(
            old.contains("version 0") && old.contains(PRINT_SETUP),
            "{old}"
        );
        let new = accept_setup(3).unwrap_err();
        assert!(
            new.contains("version 3") && new.contains("newer release"),
            "{new}"
        );
    }

    /// A host with a set-up of `version` and the directory of volumes that
    /// the set-up makes, this test's user in the place of the runtime user.
    fn with_volumes(root: &Path, version: &str) -> (Host, VolumesWanted) {
        use std::os::unix::fs::PermissionsExt;
        let root = root.canonicalize().unwrap();
        let mut host = Host::installed();
        host.as_installed = false;
        host.runtime = Some((
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
        ));
        host.setup_file = root.join("podman-setup");
        std::fs::write(&host.setup_file, format!("{version}\n")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("keys")).unwrap();
        let dir = root.join("volumes/podman/containers");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let wanted = VolumesWanted {
            backend: "containers".into(),
            data_dir: root.join("data"),
            keys_dir: root.join("keys"),
            volumes_dir: root.join("volumes"),
        };
        (host, wanted)
    }

    /// Version 1 has no volumes, and is told once how to get them; with
    /// version 2 the place and the groups are answered.
    #[tokio::test]
    async fn a_host_of_set_up_1_is_told_how_to_get_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let podman = PodmanConfig::default();
        let (host, wanted) = with_volumes(dir.path(), "1");
        let why = volumes(&host, &podman, &wanted).await.unwrap_err();
        for part in [
            "version 1",
            "everything else works as before",
            "`openseat-hub containers setup --print > podman-setup.sh`",
            "`bash podman-setup.sh`",
        ] {
            assert_eq!(why.matches(part).count(), 1, "{part}: {why}");
        }
        assert!(!why.contains("storage.volumes_dir"), "{why}");
        // What the set-up alone would not mend is said with it.
        let inside = VolumesWanted {
            volumes_dir: wanted.data_dir.join("volumes"),
            ..wanted.clone()
        };
        let why = volumes(&host, &podman, &inside).await.unwrap_err();
        assert!(
            why.contains("version 1") && why.contains("storage.volumes_dir"),
            "{why}"
        );
        // The set-up run again counts at once.
        std::fs::write(&host.setup_file, "2\n").unwrap();
        assert_eq!(
            volumes(&host, &podman, &wanted).await,
            Ok(Volumes {
                root: wanted.volumes_dir.join("podman/containers"),
                gids: (61_000, 61_999),
            })
        );
    }

    /// Each fact of the place that is not as the set-up makes it. Mutations
    /// caught: each of the refusals removed.
    #[tokio::test]
    async fn a_place_for_volumes_that_is_not_the_set_ups_is_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let (host, wanted) = with_volumes(dir.path(), "2");
        let mut podman = PodmanConfig::default();
        let root = wanted.volumes_dir.join("podman/containers");
        let refused = async |host: &Host, podman: &PodmanConfig, wanted: &VolumesWanted| {
            volumes(host, podman, wanted).await.unwrap_err()
        };
        assert!(volumes(&host, &podman, &wanted).await.is_ok());

        // The configuration's: the default place, a range that meets.
        let inside = VolumesWanted {
            volumes_dir: wanted.data_dir.join("volumes"),
            ..wanted.clone()
        };
        let why = refused(&host, &podman, &inside).await;
        assert!(why.contains("storage.volumes_dir"), "{why}");
        podman.space_uids = (20_000, 61_000);
        let why = refused(&host, &podman, &wanted).await;
        assert!(why.contains("volume_gids"), "{why}");
        podman = PodmanConfig::default();

        // The data directory by a link: `data` leads to where the volumes
        // are, and the volumes' path to where the data is.
        let base = wanted.data_dir.parent().unwrap().to_owned();
        symlink(&wanted.volumes_dir, base.join("data-link")).unwrap();
        for (data_dir, keys_dir) in [
            (base.join("data-link"), wanted.keys_dir.clone()),
            (wanted.data_dir.clone(), base.join("data-link")),
        ] {
            let linked = VolumesWanted {
                data_dir,
                keys_dir,
                ..wanted.clone()
            };
            let why = refused(&host, &podman, &linked).await;
            assert!(
                why.contains("storage.volumes_dir") && why.contains("is not for them"),
                "{why}"
            );
        }
        std::fs::create_dir_all(base.join("data/volumes/podman/containers")).unwrap();
        symlink(base.join("data/volumes"), base.join("to-data")).unwrap();
        let linked = VolumesWanted {
            volumes_dir: base.join("to-data"),
            ..wanted.clone()
        };
        let why = refused(&host, &podman, &linked).await;
        assert!(why.contains("is not for them"), "{why}");
        // A link to a place that would do is refused too: it can lead
        // elsewhere tomorrow.
        symlink(&wanted.volumes_dir, base.join("to-volumes")).unwrap();
        let linked = VolumesWanted {
            volumes_dir: base.join("to-volumes"),
            ..wanted.clone()
        };
        let why = refused(&host, &podman, &linked).await;
        assert!(why.contains("a link"), "{why}");

        // The directory itself.
        let mode = |mode| {
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for open in [0o750, 0o707, 0o500] {
            mode(open);
            let why = refused(&host, &podman, &wanted).await;
            assert!(why.contains("mode 0700"), "{open:o}: {why}");
        }
        // A set-group-ID bit that a parent gave does no harm.
        mode(0o2700);
        assert!(volumes(&host, &podman, &wanted).await.is_ok());
        mode(0o700);
        let mut another = host.clone();
        another.runtime = another.runtime.map(|(uid, gid)| (uid + 1, gid));
        let why = refused(&another, &podman, &wanted).await;
        assert!(why.contains("belongs to"), "{why}");
        std::fs::remove_dir(&root).unwrap();
        let why = refused(&host, &podman, &wanted).await;
        assert!(
            why.contains("is not there") && why.contains(PRINT_SETUP),
            "{why}"
        );
        std::fs::write(&root, "").unwrap();
        let why = refused(&host, &podman, &wanted).await;
        assert!(why.contains("not a directory"), "{why}");
        // The record of the set-up itself.
        std::fs::write(&host.setup_file, "x\n").unwrap();
        assert!(refused(&host, &podman, &wanted).await.contains("version"));
    }

    #[test]
    fn versions_outside_the_tested_line_are_refused_unless_accepted_exactly() {
        let mut i = info();
        assert_eq!(check_info(&i, None, false, true), host::Found::default());
        for v in ["4.8.3", "5.4.2"] {
            i.version.version = v.into();
            let found = check_info(&i, None, false, true);
            assert!(found.refusals[0].contains(v), "{found:?}");
        }
        i.version.version = "5.4.0".into();
        let found = check_info(&i, Some("5.4.0"), false, true);
        assert!(found.refusals.is_empty());
        assert!(found.warnings[0].contains("accept_version"));
        assert!(
            !check_info(&i, Some("5.4.1"), false, true)
                .refusals
                .is_empty()
        );
    }

    #[test]
    fn each_fact_of_info_is_refused_by_name() {
        let base = info();
        let refused = |change: &dyn Fn(&mut Info)| {
            let mut i = base.clone();
            change(&mut i);
            check_info(&i, None, false, true).refusals.join("; ")
        };
        assert!(refused(&|i| i.host.security.rootless = None).contains("rootless"));
        assert!(refused(&|i| i.host.cgroup_version = "v1".into()).contains("v2"));
        assert!(refused(&|i| i.host.cgroup_manager = "cgroupfs".into()).contains("systemd"));
        assert!(refused(&|i| i.host.cgroup_controllers.retain(|c| c != "pids")).contains("pids"));
        assert!(refused(&|i| i.host.id_mappings.uidmap.truncate(1)).contains("mapping"));
        let mut i = base.clone();
        i.host.security.selinux_enabled = Some(true);
        assert!(check_info(&i, None, true, true).refusals[0].contains("SELinux"));
        assert!(check_info(&i, None, false, true).refusals.is_empty());
        let mut i = base.clone();
        i.host.oci_runtime.path = "/opt/crun".into();
        assert!(check_info(&i, None, false, true).warnings.len() == 1);
        // Without swap accounting: refused (C116(4), C134(7)).
        assert!(check_info(&base, None, false, false).refusals[0].contains("swap"));
    }
}
