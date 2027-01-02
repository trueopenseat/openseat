//! Starting the Hub, in a fixed order: configuration, layout version,
//! migrations, keys, content types, backend and capability check,
//! clean-up of what a stopped Hub left, adoption, listeners.

use crate::listener::{self, Server};
use crate::state::{
    App, BackendConnector, ServableDomains, StoreResolver, established_text, now_ms,
};
use crate::{api, config, shutdown};
use openseat_auth::Auth;
use openseat_deploy::{Deployer, Parts, StoreRecords};
use openseat_dispatch::{Clock, DispatchOptions, Dispatcher, SystemClock, WantedSpec};
use openseat_exec::env::BuildSlots;
use openseat_exec::kinds;
use openseat_exec::logs::instance_log;
use openseat_exec::set::{Backends, KindBackend, Named, Records};
use openseat_exec::{Capabilities, Capacity};
use openseat_proxy::{ProxyConfig, ProxyService};
use openseat_secrets::Keys;
use openseat_store::HubStore;
use openseat_store::repo::{BackendRepo, SpaceRepo};
use openseat_store::sqlite::EventWriter;
use openseat_telemetry::{LineAttributes, LogTail, LogTailConfig, Metrics, StartAt};
use openseat_types::config::{BackendConfig, HubConfig, Protection};
use openseat_types::event::EventSink;
use openseat_types::helper_protocol::HELPER_SOCKET;
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::paths::{LAYOUT_VERSION, Layout};
use openseat_types::ports::Signer;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::watch;

/// How often the clean-up runs.
const HOUSEKEEPING: Duration = openseat_deploy::retention::CLEANUP_PERIOD;
/// How often the housekeeping looks at the environment keys held because
/// they could not be put right; each is tried again only once its own
/// pause, which grows to a bound, has passed (C129(1)).
const HELD_PASS: Duration = Duration::from_secs(15);
/// How often the Hub runs the own clean-up of the backends whose
/// instances are pods, beside the hourly one: that kind probes its
/// admission rules every five minutes and removes its check pods after a
/// quarter of an hour, and each of its parts keeps its own time, so a
/// pass that finds nothing due does little.
pub const PODS_PASS: Duration = Duration::from_secs(60);
/// How long to wait before adoption is tried again after it failed.
const ADOPT_RETRY: Duration = Duration::from_secs(10);
/// How often the instances are looked at for log files to export.
const LOG_EXPORT_POLL: Duration = Duration::from_secs(2);

fn private_dir(path: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| {
            format!(
                "cannot create the directory {}: {e}. Create it and give it to the Hub's user.",
                path.display()
            )
        })
}

/// Creates the data directory where it is absent, and checks that what is
/// there was written for this release's layout.
pub fn ensure_layout(layout: &Layout) -> Result<(), String> {
    ensure_layout_for(layout, true)
}

/// As [`ensure_layout`]; the empty SQLite file is made only when
/// `sqlite`: a Hub on PostgreSQL has none (5.1-C2).
pub fn ensure_layout_for(layout: &Layout, sqlite: bool) -> Result<(), String> {
    private_dir(layout.data_dir())?;
    let file = layout.layout_version_file();
    match std::fs::read_to_string(&file) {
        Ok(text) => match text.trim().parse::<u32>() {
            Ok(LAYOUT_VERSION) => Ok(()),
            Ok(found) if found > LAYOUT_VERSION => Err(format!(
                "the data directory {} has layout version {found}, and this release knows \
                 {LAYOUT_VERSION}: it was written by a newer release. Install that release, or \
                 restore the backup taken before the upgrade.",
                layout.data_dir().display()
            )),
            _ => Err(format!(
                "{} does not hold a layout version this release can use (`{}`). Restore it \
                 from a backup; the first release writes `{LAYOUT_VERSION}`.",
                file.display(),
                text.trim()
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A new data directory. The database is made here, empty, so
            // that it is the Hub's alone whatever umask the operator's
            // shell has: SQLite would create it readable by others, and
            // gives its side files the mode of the database.
            if sqlite {
                private_file(&layout.database(), b"")?;
            }
            private_file(&file, format!("{LAYOUT_VERSION}\n").as_bytes())
        }
        Err(e) => Err(format!("cannot read {}: {e}", file.display())),
    }
}

/// Creates a file with mode 0600 where none exists, and writes `content`
/// to it. An existing file is left as it is.
fn private_file(path: &Path, content: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let made = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
    match made {
        Ok(mut file) => file
            .write_all(content)
            .map_err(|e| format!("cannot write {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("cannot create {}: {e}", path.display())),
    }
}

/// The directory of the helper's socket, as the package makes it.
pub const HELPER_DIR: &str = "/run/openseat-helper";
/// The directory of `openseat-pam`'s socket, as the package makes it.
pub const PAM_DIR: &str = "/run/openseat-pam";

/// Whether something is at `path`, for [`refuse_testing_backend`]. Only
/// "not found" is absence: a link to nothing is present, and so is a path
/// that cannot be examined, below a directory this user may not search.
/// `Path::exists` is false for both.
pub fn present(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// What a process may do beyond its user: its four user ids and its
/// capability sets, as `/proc/self/status` gives them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Privileges {
    /// Real, effective, saved and file-system user id.
    pub uids: [u32; 4],
    /// The inheritable, permitted, effective and ambient capability sets.
    /// The bounding set is not here: it only limits what may be gained.
    pub inheritable: u64,
    pub permitted: u64,
    pub effective: u64,
    pub ambient: u64,
}

/// The names of the capabilities, by bit.
const CAPABILITY_NAMES: [&str; 41] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_DAC_READ_SEARCH",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETPCAP",
    "CAP_LINUX_IMMUTABLE",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_BROADCAST",
    "CAP_NET_ADMIN",
    "CAP_NET_RAW",
    "CAP_IPC_LOCK",
    "CAP_IPC_OWNER",
    "CAP_SYS_MODULE",
    "CAP_SYS_RAWIO",
    "CAP_SYS_CHROOT",
    "CAP_SYS_PTRACE",
    "CAP_SYS_PACCT",
    "CAP_SYS_ADMIN",
    "CAP_SYS_BOOT",
    "CAP_SYS_NICE",
    "CAP_SYS_RESOURCE",
    "CAP_SYS_TIME",
    "CAP_SYS_TTY_CONFIG",
    "CAP_MKNOD",
    "CAP_LEASE",
    "CAP_AUDIT_WRITE",
    "CAP_AUDIT_CONTROL",
    "CAP_SETFCAP",
    "CAP_MAC_OVERRIDE",
    "CAP_MAC_ADMIN",
    "CAP_SYSLOG",
    "CAP_WAKE_ALARM",
    "CAP_BLOCK_SUSPEND",
    "CAP_AUDIT_READ",
    "CAP_PERFMON",
    "CAP_BPF",
    "CAP_CHECKPOINT_RESTORE",
];

/// The names of the capabilities in `set`, or the bit for one unnamed.
pub fn capability_names(set: u64) -> Vec<String> {
    (0..64u32)
        .filter(|bit| set & (1u64 << bit) != 0)
        .map(|bit| {
            CAPABILITY_NAMES
                .get(bit as usize)
                .map_or_else(|| format!("capability {bit}"), |name| (*name).to_owned())
        })
        .collect()
}

/// Reads the `Uid:` line and the capability sets from the text of a
/// `/proc/<pid>/status` file. A line that is missing or cannot be read is
/// an error: the refusal then fails closed.
pub fn parse_privileges(status: &str) -> Result<Privileges, String> {
    let line = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
            .map(str::trim)
            .ok_or_else(|| format!("the line `{key}:` is missing"))
    };
    let mask = |key: &str| {
        let text = line(key)?;
        u64::from_str_radix(text, 16).map_err(|_| format!("`{key}: {text}` is not a mask"))
    };
    let uid_text = line("Uid")?;
    let uids: Vec<u32> = uid_text
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| format!("`Uid: {uid_text}` is not four user ids"))?;
    let uids: [u32; 4] = uids
        .try_into()
        .map_err(|_| format!("`Uid: {uid_text}` is not four user ids"))?;
    Ok(Privileges {
        uids,
        inheritable: mask("CapInh")?,
        permitted: mask("CapPrm")?,
        effective: mask("CapEff")?,
        ambient: mask("CapAmb")?,
    })
}

/// This process's privileges, from `/proc/self/status`; an error when the
/// file cannot be read or parsed.
pub fn privileges() -> Result<Privileges, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("/proc/self/status cannot be read ({e})"))?;
    parse_privileges(&status).map_err(|e| format!("/proc/self/status: {e}"))
}

/// Refuses a Hub with a `process` backend, the testing backend, where its
/// content could act with more than an unprivileged user's rights: content
/// there runs as the Hub's user, with no sandbox. The Hub must hold no
/// user id 0 (real, effective, saved or file-system) and no capability in
/// its inheritable, permitted, effective or ambient set, as `privileges`
/// says; when they could not be read, it is refused. The helper and
/// `openseat-pam` trust the Hub's user, so on a host where either is set
/// up, content could start units as any space, or try the host's
/// passwords past the Hub's throttles. Their presence is asked of
/// `present` (see [`present`]): the directories of both sockets, the
/// sockets themselves, and the socket of every configured `pam` provider.
/// When none is present, a `pam` provider is refused all the same: the
/// host's passwords would pass through a Hub that protects nothing.
///
/// Nothing lifts these refusals, `safeguards.allow_unprotected` included.
/// A `process` entry beside another backend
/// is refused when the configuration is read (`[[backends]]`), so that
/// refusal is not repeated here. [`build_with_clocks`], through which
/// every `build*` goes, calls this first; `serve` also calls it before it
/// sets up telemetry, and `check` reports it.
pub fn refuse_testing_backend(
    config: &HubConfig,
    privileges: Result<Privileges, String>,
    present: impl Fn(&Path) -> bool,
) -> Result<(), String> {
    let Some(testing) = config.backends.iter().find(|b| b.kind.testing_only()) else {
        return Ok(());
    };
    let start = format!(
        "the backend `{}` is of kind `process`, the testing backend, whose content runs as the \
         Hub's own user with no sandbox",
        testing.name
    );
    let privileges = privileges.map_err(|why| {
        format!(
            "{start}, and whether the Hub holds root's user id or a capability cannot be told: \
             {why}. Run the Hub where /proc is mounted, or use a backend of kind `systemd`."
        )
    })?;
    if privileges.uids.contains(&0) {
        let [real, effective, saved, fs] = privileges.uids;
        return Err(format!(
            "{start}, and the Hub runs with user id 0 (real {real}, effective {effective}, saved \
             {saved}, file system {fs}), so that content would run as root or could become root. \
             Run the Hub as an unprivileged user that owns its data directory, or use a backend \
             of kind `systemd`."
        ));
    }
    let sets = [
        ("ambient", privileges.ambient),
        ("effective", privileges.effective),
        ("permitted", privileges.permitted),
        ("inheritable", privileges.inheritable),
    ];
    let held: Vec<String> = sets
        .iter()
        .filter(|(_, set)| *set != 0)
        .map(|(name, set)| format!("{name}: {}", capability_names(*set).join(", ")))
        .collect();
    if !held.is_empty() {
        return Err(format!(
            "{start}, and the Hub holds capabilities ({}): content inherits the ambient ones, and \
             the Hub's own process could use the others for it. Start the Hub with no \
             capability at all: drop them (`AmbientCapabilities=` and `CapabilityBoundingSet=` \
             of its unit, `--cap-drop=ALL` of a container). The testing backend needs none, not \
             even CAP_NET_BIND_SERVICE: listen on a port above 1023.",
            held.join("; ")
        ));
    }
    let mut paths: Vec<(PathBuf, String)> = vec![
        (
            PathBuf::from(HELPER_DIR),
            "the directory of the socket of openseat-helper".to_owned(),
        ),
        (
            PathBuf::from(HELPER_SOCKET),
            "the socket of openseat-helper".to_owned(),
        ),
        (
            PathBuf::from(PAM_DIR),
            "the directory of the socket of openseat-pam".to_owned(),
        ),
        (
            PathBuf::from(openseat_types::pam_protocol::PAM_SOCKET),
            "the socket of openseat-pam".to_owned(),
        ),
    ];
    // The helper of this configuration's own prefix, when it has a
    // namespace (C156): the default's are looked for all the same, as a
    // helper of any prefix trusts the Hub's user.
    let prefix = config.isolation.prefix();
    if prefix.namespace().is_some() {
        paths.push((
            prefix.helper_socket_dir(),
            "the directory of the socket of openseat-helper of this namespace".to_owned(),
        ));
        paths.push((
            prefix.helper_socket(),
            "the socket of openseat-helper of this namespace".to_owned(),
        ));
    }
    for provider in &config.auth.providers {
        if let Some(socket) = &provider.socket
            && !paths.iter().any(|(path, _)| path == socket)
        {
            paths.push((
                socket.clone(),
                format!(
                    "the socket of openseat-pam that the `pam` provider `{}` names",
                    provider.id
                ),
            ));
        }
    }
    for (path, what) in paths {
        if present(&path) {
            return Err(format!(
                "{start}, and {} is present ({what}; a link to nothing, or a path that cannot be \
                 examined, counts as present). openseat-helper and openseat-pam trust the Hub's \
                 user, so content on the testing backend could start units as any space or try \
                 the host's passwords. On a host with the helper or openseat-pam, use a backend \
                 of kind `systemd`; run the testing backend only on a machine where neither is \
                 set up.",
                path.display()
            ));
        }
    }
    if let Some(pam) = config
        .auth
        .providers
        .iter()
        .find(|p| p.kind == openseat_types::config::ProviderKind::Pam)
    {
        return Err(format!(
            "{start}, and the sign-in provider `{}` is of type `pam`: it would check the \
             passwords of this host's accounts through a Hub that protects nothing, whose \
             content can read what the Hub reads and act as the Hub. \
             `safeguards.allow_unprotected` does not lift this. Remove the `pam` provider from \
             [[auth.providers]], or use a backend of kind `systemd` with openseat-pam set up.",
            pam.id
        ));
    }
    Ok(())
}

/// When the probe is tried again after it did not decide what the Hub
/// needs to know.
#[derive(Clone, Copy, Debug)]
struct ProbeDelays {
    /// While the helper does not answer.
    unreachable: Duration,
    /// After a probe that left a required protection undecided because
    /// attempts were not made; as for adoption. Doubled after each such
    /// probe, up to `undecided_max`: a cause that stays, such as a
    /// missing program, must not have probe units started all the time.
    undecided: Duration,
    undecided_max: Duration,
}

const PROBE_DELAYS: ProbeDelays = ProbeDelays {
    unreachable: Duration::from_secs(30),
    undecided: ADOPT_RETRY,
    undecided_max: Duration::from_secs(5 * 60),
};

/// Why a probe must be tried again.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ProbeAgain {
    /// The helper could not be asked.
    Unreachable(String),
    /// These required protections are not established, and only because
    /// attempts were not made. Nothing speaks against them.
    Undecided(Vec<String>),
}

/// Whether what a backend established calls for another try. It does not
/// when every watched protection is decided: established, or seen
/// missing. Another try would only say the same. A backend that could not
/// establish anything (its helper does not answer) is tried again, and so
/// is one that left a watched protection pending: nothing speaks against
/// it, and a later try may establish it.
///
/// The watched protections are the required ones and, whatever `require`
/// says, the two the safeguards are decided by ([`watched`]).
fn probe_again(
    result: &Result<Capabilities, String>,
    required: &[Protection],
) -> Option<ProbeAgain> {
    match result {
        Err(why) => Some(ProbeAgain::Unreachable(why.clone())),
        Ok(caps) => {
            let undecided: Vec<String> = required
                .iter()
                .filter(|protection| {
                    let Some(protection) = crate::state::exec_protections(&[**protection]).pop()
                    else {
                        return false;
                    };
                    caps.report(protection).is_some_and(|report| {
                        report
                            .columns()
                            .iter()
                            .any(|c| matches!(c, openseat_exec::Established::Pending { .. }))
                    })
                })
                .map(|protection| protection.as_str().to_owned())
                .collect();
            (!undecided.is_empty()).then_some(ProbeAgain::Undecided(undecided))
        }
    }
}

/// The protections a backend is probed again for while one is pending:
/// the required ones, with `distinct_identity` and `fs_isolation`, which
/// decide whether the backend is unprotected (C50) whatever `require` says.
///
/// A backend whose instances are pods starts no content at all while a
/// protection is not probed, whatever `require` names (`every`): there
/// every protection is watched. A cluster showed why: the probe of the
/// memory limit gave no answer at one start in four, `resource_limits`
/// was required by nobody and so never probed again, and every start of
/// content was refused until the Hub was started anew.
fn watched(required: &[Protection], every: bool) -> Vec<Protection> {
    let mut watched = required.to_vec();
    let more: &[Protection] = if every {
        &Protection::ALL
    } else {
        &[Protection::DistinctIdentity, Protection::FsIsolation]
    };
    for protection in more {
        if !watched.contains(protection) {
            watched.push(*protection);
        }
    }
    watched
}

/// Probes again, on a timer, until a probe has decided every watched
/// protection. `again` is why the probe before did not.
async fn probe_until_decided<F, Fut>(
    mut probe: F,
    required: Vec<Protection>,
    delays: ProbeDelays,
    mut again: ProbeAgain,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Capabilities, String>>,
{
    let mut undecided_wait = delays.undecided;
    loop {
        let wait = match &again {
            ProbeAgain::Unreachable(_) => delays.unreachable,
            ProbeAgain::Undecided(_) => {
                let wait = undecided_wait;
                undecided_wait = (undecided_wait * 2).min(delays.undecided_max);
                wait
            }
        };
        tokio::time::sleep(wait).await;
        match probe_again(&probe().await, &required) {
            None => {
                tracing::info!(
                    "the host was probed again and every required protection, and each the \
                     safeguards are decided by, is decided; `openseat-hub check` shows each"
                );
                return;
            }
            Some(next) => {
                match &next {
                    ProbeAgain::Unreachable(why) => {
                        tracing::warn!("the host could still not be probed: {why}");
                    }
                    ProbeAgain::Undecided(names) => tracing::warn!(
                        "the probe again did not get to every attempt; still undecided: {}",
                        names.join(", ")
                    ),
                }
                again = next;
            }
        }
    }
}

/// Has a backend's kind try again a refusal of its runtime while it
/// stands (C146(4), C148(2), C149(1)): a refusal found after the start,
/// such as sources of liveness a run's container could not show, is not
/// kept until the Hub restarts. Whether it refuses is looked at every
/// `delays.unreachable`, as a helper that does not answer is; while it
/// refuses, the kind tries again at once, then after `delays.undecided`,
/// doubled each time up to `delays.undecided_max`, as an undecided probe
/// is. The try stops, removes and changes nothing that runs
/// ([`openseat_exec::Backend::retry_runtime`]), which a new establishment
/// of a backend that serves would. A try does not end the refusal by
/// itself when nothing of the Hub runs: the kind then lets one start
/// through as the test, and the refusal ends when that start is seen. The
/// refusal is said once, when it is first seen, and its end once. One
/// task per configured backend, started once, for as long as the Hub
/// runs.
async fn retry_while_refused<R, F, Fut>(name: String, refusal: R, mut retry: F, delays: ProbeDelays)
where
    R: Fn() -> Option<String>,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut wait = delays.unreachable;
    let mut refused = false;
    loop {
        tokio::time::sleep(wait).await;
        let Some(why) = refusal() else {
            if refused {
                tracing::info!(
                    backend = %name,
                    "the backend no longer refuses its runtime: the runs that waited for it start"
                );
                refused = false;
            }
            wait = delays.unreachable;
            continue;
        };
        if refused {
            wait = (wait * 2).min(delays.undecided_max);
        } else {
            wait = delays.undecided;
            tracing::warn!(
                backend = %name,
                "the backend refuses its runtime and starts nothing: {why}. Its runs wait, \
                 queued; the refusal is tried again now, and then less often while it stands: \
                 at each try one start is let through as the test"
            );
            refused = true;
        }
        if let Err(e) = retry().await {
            tracing::warn!(
                backend = %name,
                "the backend still refuses its runtime: {e}"
            );
        }
    }
}

/// Has every backend establish its protections as the Hub starts. A
/// backend that cannot establish them yet (its helper is not running)
/// does not keep the Hub from serving its API: deployments to it are
/// refused meanwhile, and it is tried again until it has.
///
/// The same holds for a probe that did not get to every attempt, as
/// happens on a busy machine. An attempt that was not made is not a
/// protection, so deployments that require it are refused; but it is no
/// sign of a missing protection either, so the Hub does not stay that way
/// until it is restarted: the backend is tried again.
async fn establish_at_start(
    backends: &Arc<Backends>,
    observer: &Arc<crate::safeguards::Observer>,
    apart: &HashSet<String>,
    of_pods: &HashSet<String>,
    delays: ProbeDelays,
) {
    // Each backend starts from what its last recorded check decided, so a
    // probe that fails now keeps a protection found missing before.
    for name in backends.names() {
        if apart.contains(name) {
            continue;
        }
        observer.start_from_record(name).await;
        // C83: a kind compares what was recorded and may take it, so that
        // its next establishment runs no probe for it.
        if let Some(named) = backends.get(name) {
            let last = observer.last_established(name).await;
            if !named.backend.establish_needed(last).await {
                tracing::info!(
                    backend = %name,
                    "the protections recorded for this Hub and runtime are taken; no probe runs \
                     for them (`openseat-hub check --again` probes each again)"
                );
            }
        }
    }
    for (name, result) in backends.establish_all_but(apart).await {
        let Some(named) = backends.get(&name) else {
            continue;
        };
        {
            let (seen, asked) = (Arc::clone(backends), Arc::clone(backends));
            let (of, on) = (name.clone(), name.clone());
            tokio::spawn(retry_while_refused(
                name.clone(),
                move || seen.runtime_refusal(&of).ok().flatten(),
                move || {
                    let (asked, on) = (Arc::clone(&asked), on.clone());
                    async move { asked.retry_runtime(&on).await.map_err(|e| e.message) }
                },
                delays,
            ));
        }
        // What it declares now, established or still pending, is recorded
        // when the probe answered, counted and, when unprotected, written
        // as an event (C25, C43).
        observer
            .established(
                &name,
                &named.backend.capabilities(),
                named.backend.kind_version(),
                true,
                result.is_ok(),
            )
            .await;
        let required = watched(
            &crate::state::config_protections(&named.required),
            of_pods.contains(&name),
        );
        let result = result.map_err(|e| e.message);
        let Some(again) = probe_again(&result, &required) else {
            continue;
        };
        match &again {
            ProbeAgain::Unreachable(why) => tracing::error!(
                backend = %name,
                "the host's protections could not be established: {why}. Every deployment is \
                 refused until they are; trying again every {} seconds.",
                delays.unreachable.as_secs()
            ),
            ProbeAgain::Undecided(names) => tracing::error!(
                backend = %name,
                "the probe did not get to every attempt, so these protections are undecided: \
                 {}. Nothing was seen to be allowed. Deployments that require them are refused, \
                 and the safeguards keep what an earlier probe decided, until a probe has \
                 decided them; trying again in {} seconds, then less often.",
                names.join(", "),
                delays.undecided.as_secs()
            ),
        }
        let backend = Arc::clone(&named.backend);
        let observer = Arc::clone(observer);
        tokio::spawn(probe_until_decided(
            move || {
                let backend = Arc::clone(&backend);
                let observer = Arc::clone(&observer);
                let name = name.clone();
                async move {
                    let result = backend.establish().await.map_err(|e| e.message);
                    observer
                        .established(
                            &name,
                            &backend.capabilities(),
                            backend.kind_version(),
                            false,
                            result.is_ok(),
                        )
                        .await;
                    result
                }
            },
            required,
            delays,
            again,
        ));
    }
}

/// Records the images each backend found once established (stage 4.3,
/// piece 4.3-G): every image id with its platform, and the interpreters
/// and tools configured for it when it is first seen. A backend that
/// cannot answer now is said in the log; a deployment to it records them
/// again before it chooses one.
async fn record_images(backends: &Backends, store: &HubStore, apart: &HashSet<String>) {
    use openseat_store::repo::ImageRepo;
    for (name, found) in backends.images_but(apart).await {
        let found = match found {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!(backend = %name, "its images could not be examined: {e}");
                continue;
            }
        };
        for image in &found {
            if image.id.is_some()
                && let Some(reason) = &image.reason
            {
                tracing::warn!(
                    backend = %name,
                    image = %image.name,
                    "the image cannot be used: {reason}"
                );
            }
            for problem in &image.problems {
                tracing::warn!(backend = %name, image = %image.name, "{problem}");
            }
            let Some(row) = openseat_deploy::images::row_of(&name, image, now_ms()) else {
                tracing::warn!(
                    backend = %name,
                    image = %image.name,
                    "the image is not in the runtime user's storage: {}",
                    image.reason.as_deref().unwrap_or("no id")
                );
                continue;
            };
            if let Err(e) = store.record_image(&row).await {
                tracing::warn!(backend = %name, "an image could not be recorded: {e}");
            }
        }
    }
}

/// What the backends whose instances are pods of a cluster need of this
/// Hub; `None` when no such backend is configured, so that an
/// installation without one gets no agent authority among its keys.
async fn remote_parts(
    config: &HubConfig,
    layout: &Layout,
    store: &HubStore,
    holding: &Arc<crate::database::Holding>,
    hub_lock: Option<&crate::hub_lock::HubLock>,
) -> Result<Option<kinds::RemoteParts>, String> {
    if !kinds::entries(config)
        .into_iter()
        .any(kinds::runs_elsewhere)
    {
        return Ok(None);
    }
    let set = crate::agent_authority::load_or_create(&config.server.keys_dir)?;
    let installation = store
        .installation_id()
        .await
        .map_err(|e| format!("the installation's id cannot be read: {e}"))?;
    // The member's id is its holder's name in the rows, and the node's
    // lasting name is the hint on the pods (C32). A command has no
    // member and makes no pod; it neither reads nor uses up the mark of
    // the last stop, which is for the Hub that starts next.
    let (member_id, owner_name, sweeps) = match holding.member() {
        Some(member) => (
            member.id().as_str().to_owned(),
            member.name().to_owned(),
            crate::remote_sweep::at_start(store, layout, config).await?,
        ),
        None => (
            "command".to_owned(),
            "command".to_owned(),
            std::collections::BTreeMap::new(),
        ),
    };
    Ok(Some(kinds::RemoteParts {
        records: Arc::new(crate::remote_records::StoreRecords(store.clone())),
        // Claims of user ids are changed only while this process holds
        // (piece 6.1-G): the gate does not keep the hold alive.
        holders: Arc::new(
            crate::remote_records::StoreHolders::new(store.clone()).while_current({
                let gate = Arc::downgrade(holding);
                Arc::new(move || gate.upgrade().is_some_and(|holding| holding.is_current()))
            }),
        ),
        authorities: openseat_exec::remote::authority::Authorities::new(set),
        installation,
        member_id,
        owner_name,
        sweeps,
        gates: openseat_exec::remote::machine::SweepGates::default(),
        api: None,
        rooms: openseat_exec::kubernetes::tasks::PodRooms::default(),
        hub_sockets: openseat_exec::remote::hub_socket::HubSocketEntry::default(),
        examine: None,
        // C89: the API's changes, `env` and `stop` wait for `hub.lock`;
        // C96 (2): an exclusive lock stands down on `agent.epoch_lower`.
        fence: hub_lock.map(|lock| lock.fence().clone()),
        // 6.4-J: the members of a database outside the cluster stand down
        // too: they are the Hubs a stale copy of it may overtake, and the
        // database fences only the members that share it.
        stand_down: hub_lock.is_some_and(|lock| {
            lock.mode() == crate::hub_lock::Mode::Exclusive
                || matches!(lock.scope(), crate::hub_lock::Scope::Copy(_))
        }),
        // C96 (3): only the first of a copy raises the epoch floor.
        alone: hub_lock.is_some_and(crate::hub_lock::HubLock::alone),
    }))
}

/// Takes `hub.lock` for a Hub with a `kubernetes` backend (stage 6, C89,
/// 6.4-J): exclusive on SQLite; shared for the members of a PostgreSQL
/// database, in the installation's scope inside the cluster and in the
/// scope of their copy outside it ([`crate::hub_lock::scope_for`]). Its gate is the one every call on
/// the data directory asks. `None` for a Hub of the other kinds alone. A
/// lock found lost later ends the process.
pub async fn take_hub_lock(
    config: &HubConfig,
    layout: &Layout,
    on_lost: crate::hub_lock::OnLost,
) -> Result<Option<Arc<crate::hub_lock::HubLock>>, String> {
    use crate::hub_lock::{HubLock, scope_of};
    if !kinds::entries(config)
        .into_iter()
        .any(kinds::runs_elsewhere)
    {
        return Ok(None);
    }
    let (scope, mode) = scope_of(config).await?;
    // Under admission, which the caller lets go once the Hub's epoch is
    // settled (`HubLock::release_admission`): see the module `hub_lock`.
    let lock = HubLock::take_admitted(
        layout.data_dir(),
        &scope,
        mode,
        &crate::database::holder("hub"),
        on_lost,
    )?;
    openseat_types::fence::install(lock.fence());
    tracing::info!(
        lock = %lock.path().display(),
        mode = lock.mode().as_str(),
        alone = lock.alone(),
        "hub.lock is held and confirmed every 5 s (C89)"
    );
    Ok(Some(Arc::new(lock)))
}

/// What a Hub does when its `hub.lock` is found lost: it ends at once,
/// and does nothing more (C89). The service manager may start it again,
/// and the new start takes the lock anew or is refused.
pub fn end_on_lost_lock() -> crate::hub_lock::OnLost {
    Box::new(|why| {
        tracing::error!("{why}. The Hub ends now (C89)");
        eprintln!("openseat-hub: {why}. The Hub ends now (C89)");
        // What was written is flushed, then the process ends from this
        // thread at once: no other thread of it goes on changing anything.
        // (`_exit` itself is unsafe, which the workspace forbids.)
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let _ = std::io::Write::flush(&mut std::io::stdout());
        std::process::exit(EXIT_LOCK_LOST);
    })
}

/// The exit status of a Hub that lost `hub.lock`.
pub const EXIT_LOCK_LOST: i32 = 75;

/// A configured backend with what was made for it.
pub(crate) type Made = (BackendConfig, Arc<dyn KindBackend>);

/// Every backend of the configuration, made by the kinds' factory, or
/// given by a test for an entry of the `test` kind. The declarations of
/// each are checked, a given one's too. `records` are the records of
/// backends the kinds keep what is theirs in (the `podman` kind's
/// container-side ids).
///
/// `observe` is set by `openseat-hub check`: kinds then check and probe,
/// and remove nothing (C134(4)). `remote` is what a kind whose instances
/// run elsewhere needs of a running Hub (stage 6); without it such a kind
/// is not made. `check` has none to give: the entries of such kinds are
/// then left out of what is made, and `check` says of each that it was
/// not examined ([`crate::check`]), which is no fault of the
/// configuration.
pub(crate) fn make_backends(
    config: &HubConfig,
    layout: &Layout,
    given: Vec<(String, Arc<dyn KindBackend>)>,
    records: Arc<dyn Records>,
    observe: bool,
    remote: Option<&kinds::RemoteParts>,
) -> Result<Vec<Made>, String> {
    let builds = config::build_settings(config);
    // The runner's limit of a run's log, which a kind's log server follows
    // (R13).
    let run_log_limit = config::deploy_config(config).runs.log_limit;
    // One limit of concurrent builds for the whole Hub.
    let slots = BuildSlots::for_settings(&builds);
    let mut given: HashMap<String, Arc<dyn KindBackend>> = given.into_iter().collect();
    let mut made = Vec::new();
    for entry in kinds::entries(config) {
        if observe && remote.is_none() && kinds::runs_elsewhere(entry) {
            continue;
        }
        let backend = match given.remove(&entry.name) {
            Some(backend) if kinds::given_by_test(entry) => backend,
            Some(_) => {
                return Err(format!(
                    "the backend `{}` is built from its entry; a test gives only a backend of \
                     kind `test`",
                    entry.name
                ));
            }
            None => kinds::make(
                config,
                entry,
                layout,
                builds.clone(),
                &slots,
                Arc::clone(&records),
                observe,
                run_log_limit,
                remote,
            )?,
        };
        kinds::check_declarations(entry.kind, &backend.capabilities())
            .map_err(|why| format!("the backend `{}`: {why}", entry.name))?;
        made.push((entry.clone(), backend));
    }
    let mut left: Vec<String> = given.into_keys().collect();
    left.sort();
    if let Some(name) = left.first() {
        return Err(format!(
            "a backend `{name}` was given, and no entry of `[[backends]]` has that name"
        ));
    }
    Ok(made)
}

/// The budgets of the backends that count their own capacity (C26): each
/// must give `max_instances`; `max_memory` is optional.
fn own_budgets(
    made: &[Made],
) -> Result<std::collections::BTreeMap<String, (u32, Option<u64>)>, String> {
    let mut budgets = std::collections::BTreeMap::new();
    for (entry, backend) in made {
        if backend.capabilities().capacity != Capacity::Own {
            continue;
        }
        let Some(instances) = entry.max_instances else {
            return Err(format!(
                "the backend `{}` counts its own capacity: give its entry `max_instances`, and \
                 `max_memory` where its memory is limited",
                entry.name
            ));
        };
        budgets.insert(
            entry.name.clone(),
            (instances, entry.max_memory.map(|m| m.as_bytes())),
        );
    }
    Ok(budgets)
}

/// Opens the database and the keys and wires every crate together. Must
/// be called inside a tokio runtime. Nothing listens yet, and nothing
/// that a stopped Hub left is touched: see [`recover`].
pub async fn build(config: HubConfig, metrics: Option<Metrics>) -> Result<Arc<App>, String> {
    build_with_clock(config, metrics, Arc::new(openseat_auth::SystemClock)).await
}

/// As [`build`], with the clock that sign-in goes by. Tests move it to
/// let a code or a session expire.
pub async fn build_with_clock(
    config: HubConfig,
    metrics: Option<Metrics>,
    auth_clock: Arc<dyn openseat_auth::Clock>,
) -> Result<Arc<App>, String> {
    build_with(
        config,
        metrics,
        auth_clock,
        crate::eval_child::Checker::of_this_program(),
    )
    .await
}

/// As [`build_with_clock`], with the program that evaluates the operator's
/// content types in a process of its own. A test program is no Hub, so
/// its tests name the Hub's binary here.
pub async fn build_with(
    config: HubConfig,
    metrics: Option<Metrics>,
    auth_clock: Arc<dyn openseat_auth::Clock>,
    checker: crate::eval_child::Checker,
) -> Result<Arc<App>, String> {
    build_with_clocks(
        config,
        metrics,
        auth_clock,
        checker,
        Arc::new(SystemClock::new()),
    )
    .await
}

/// As [`build_with`], with the clock that runs, deployments and the
/// scheduler go by. Tests set its wall time to just before a firing.
pub async fn build_with_clocks(
    config: HubConfig,
    metrics: Option<Metrics>,
    auth_clock: Arc<dyn openseat_auth::Clock>,
    checker: crate::eval_child::Checker,
    clock: Arc<dyn Clock>,
) -> Result<Arc<App>, String> {
    build_app(
        config,
        metrics,
        auth_clock,
        checker,
        clock,
        Given {
            given: Vec::new(),
            served: Vec::new(),
        },
        Opening::Hub,
    )
    .await
}

/// As [`build`], for a command that writes beside the Hub, such as
/// `init-admin`: it refuses at once while another process holds the
/// database (`storage.database_in_use`), and does not wait for it (C44).
/// It refuses a pending marker of `db copy` rather than settling it
/// (C62(3)).
pub async fn build_for_command(config: HubConfig) -> Result<Arc<App>, String> {
    build_app(
        config,
        None,
        Arc::new(openseat_auth::SystemClock),
        crate::eval_child::Checker::of_this_program(),
        Arc::new(SystemClock::new()),
        Given {
            given: Vec::new(),
            served: Vec::new(),
        },
        Opening::Command,
    )
    .await
}

/// As [`build_with_clocks`], with the backends a test gives for the
/// entries of kind `test`, by name (C55). Every other entry is built from
/// the configuration; production passes none.
pub async fn build_with_backends(
    config: HubConfig,
    metrics: Option<Metrics>,
    auth_clock: Arc<dyn openseat_auth::Clock>,
    checker: crate::eval_child::Checker,
    clock: Arc<dyn Clock>,
    given: Vec<(String, Arc<dyn KindBackend>)>,
) -> Result<Arc<App>, String> {
    build_app(
        config,
        metrics,
        auth_clock,
        checker,
        clock,
        Given {
            given,
            served: Vec::new(),
        },
        Opening::Hub,
    )
    .await
}

/// As [`build_with_backends`], where some backends a test gives carry the
/// streams of their units' Hub sockets to the Hub (a remote kind over the
/// tests' host pods): the Hub gives each of `served` its server of pinned
/// streams, as it gives the one a configured `kubernetes` entry has.
pub async fn build_with_relayed_backends(
    config: HubConfig,
    metrics: Option<Metrics>,
    auth_clock: Arc<dyn openseat_auth::Clock>,
    checker: crate::eval_child::Checker,
    clock: Arc<dyn Clock>,
    given: Vec<(String, Arc<dyn KindBackend>)>,
    served: Vec<openseat_exec::remote::hub_socket::HubSocketEntry>,
) -> Result<Arc<App>, String> {
    build_app(
        config,
        metrics,
        auth_clock,
        checker,
        clock,
        Given { given, served },
        Opening::Hub,
    )
    .await
}

/// Who opens the database: a Hub waits for another holder's lease to run
/// out and settles a pending marker of `db copy`; a command, such as
/// `init-admin`, refuses at once and refuses such a marker (C44, C62(3)).
#[derive(Clone, Copy)]
enum Opening {
    Hub,
    Command,
}

/// The backends a command neither establishes nor asks for their images:
/// those whose instances are pods of a cluster. What the first cluster
/// showed: `init-admin` made every probe pod and check pod of a start and
/// took as long, to write one row. A Hub leaves none apart.
fn left_apart(config: &HubConfig, opening: Opening) -> HashSet<String> {
    match opening {
        Opening::Hub => HashSet::new(),
        Opening::Command => of_pods(config),
    }
}

/// The backends whose instances are pods of a cluster: the ones a command
/// leaves apart, and the ones whose own clean-up the Hub runs every
/// [`PODS_PASS`].
fn of_pods(config: &HubConfig) -> HashSet<String> {
    kinds::entries(config)
        .into_iter()
        .filter(|entry| kinds::runs_elsewhere(entry))
        .map(|entry| entry.name.clone())
        .collect()
}

/// The own clean-up of the backends whose instances are pods, between two
/// of the Hub's hourly ones (which run it too). Without it a rule that is
/// removed from the cluster would show after an hour, not after five
/// minutes, and a check pod would stay as long.
async fn pods_pass(app: &App, names: &HashSet<String>) {
    if names.is_empty() || !app.holding.can_work() {
        return;
    }
    for (name, done) in app.backends.housekeeping_of(names).await {
        if let Err(e) = done {
            tracing::warn!(backend = %name, "the backend's own clean-up failed: {}", e.message);
        }
    }
}

/// What a test gives a Hub it builds: backends for entries of the `test`
/// kind, and the late-bound servers those backends' Hub sockets wait for.
struct Given {
    given: Vec<(String, Arc<dyn KindBackend>)>,
    served: Vec<openseat_exec::remote::hub_socket::HubSocketEntry>,
}

/// What every `build*` comes to: the refusals of a start come first, so
/// that no way of building a Hub passes them by.
async fn build_app(
    config: HubConfig,
    metrics: Option<Metrics>,
    auth_clock: Arc<dyn openseat_auth::Clock>,
    checker: crate::eval_child::Checker,
    clock: Arc<dyn Clock>,
    Given { given, served }: Given,
    opening: Opening,
) -> Result<Arc<App>, String> {
    refuse_testing_backend(&config, privileges(), present)?;
    crate::environment::before_opening(&config)?;
    if let Some(problem) = config::extension_problem(&config) {
        return Err(problem);
    }
    let layout = config::layout(&config);
    ensure_layout_for(
        &layout,
        config.database.kind == openseat_types::config::DatabaseKind::Sqlite,
    )?;
    // C89: before the database is opened, `hub.lock`; a second Hub on
    // the volume, in either mode, is refused here. A command takes none.
    let hub_lock = match opening {
        Opening::Hub => take_hub_lock(&config, &layout, end_on_lost_lock()).await?,
        Opening::Command => None,
    };
    // In the order of C44 on PostgreSQL: checked, migrated when new, held,
    // then migrated further.
    // A Hub settles a pending marker of `db copy`; a command refuses it
    // (C61(8), C62(3)).
    let (lease_wait, settles) = match opening {
        Opening::Hub => (crate::database::START_WAIT, true),
        Opening::Command => (Duration::ZERO, false),
    };
    let opened = crate::database::open_as(
        &config,
        &layout,
        &crate::database::holder("hub"),
        lease_wait,
        settles,
    )
    .await?;
    // Renewed since it was taken (C56); a lease lost from here on stops
    // the start.
    let holding = opened.holding;
    let store = opened.store;
    // A start that is refused from here on has opened the database and
    // joined: it closes the database before it answers, so that the
    // next start in this process is not refused by connections that
    // are still open (C116). The member's lock goes with the values.
    let closing = store.clone();
    let built: Result<Arc<App>, String> = async move {
        // After the migrations and, in a cluster, once this node is active: a
        // node that still makes galaxies sees it from then on, and makes none
        // beside it (GX-78).
        if let (Opening::Hub, false) = (opening, config.galaxies.enabled)
            && let Some(refusal) = crate::galaxies_off::Left::of(&store).await?.refusal()
        {
            return Err(format!("the Hub does not start: {refusal}"));
        }
        let keys = Keys::load_or_create(&config.server.keys_dir).map_err(|e| {
            format!(
                "the keys in {} cannot be used: {e}",
                config.server.keys_dir.display()
            )
        })?;
        let registry = Arc::new(
            config::registry(&config)
                .map_err(|e| format!("the content types cannot be loaded: {}", e.message))?,
        );
        // The records of backends, over the store: the set reads them, and
        // the kinds keep what is theirs there.
        let records: Arc<dyn Records> = Arc::new(StoreRecords::new(Arc::new(store.clone())));
        // What a backend of pods needs of this Hub (stage 6): its rows,
        // its authority, who it is, and what the last stop and the
        // operator said of the sweep of pods without a row (C35).
        // C94: a Hub outside the cluster refuses a database that does not
        // record that its Hubs take `hub.lock`.
        if config.kubernetes_outside() && hub_lock.is_some() {
            crate::database::refuse_without_hub_lock(&store).await?;
            // 6.4-J: a Hub of release 6.4-D, which takes no admission and
            // knows no 6.4-J lock, refuses a database that a Hub outside
            // uses (C104 (4)). Made by Hubs outside only, so that inside
            // Hubs are upgraded as before.
            store
                .record_outside(crate::state::now_ms())
                .await
                .map_err(|e| {
                    format!("the use of the database by a Hub outside cannot be recorded: {e}")
                })?;
        }
        let remote = remote_parts(&config, &layout, &store, &holding, hub_lock.as_deref()).await?;
        let sweep_gates = remote
            .as_ref()
            .map(|parts| parts.gates.clone())
            .unwrap_or_default();
        let made = make_backends(
            &config,
            &layout,
            given,
            Arc::clone(&records),
            false,
            remote.as_ref(),
        )?;
        // A cluster whose API cannot be reached costs a start one wait and
        // not one for each thing asked of it. The backend is not
        // established then, and is tried again once the Hub serves.
        let starting = match opening {
            Opening::Hub => Some(sweep_gates.starting()),
            Opening::Command => None,
        };
        let budgets = own_budgets(&made)?;
        // C50: a backend unprotected by its declarations, before anything is
        // established, refuses a start over what it should not hold.
        let declared_unprotected: Vec<String> = made
            .iter()
            .filter(|(_, backend)| backend.capabilities().unprotected())
            .map(|(entry, _)| entry.name.clone())
            .collect();
        if !declared_unprotected.is_empty() {
            let stored = crate::safeguards::Stored::of(&store).await?;
            crate::safeguards::start_refusal(&config, &declared_unprotected, stored)?;
        }
        let kinds: HashMap<String, String> = made
            .iter()
            .map(|(entry, _)| (entry.name.clone(), entry.kind.as_str().to_owned()))
            .collect();
        // The store learns the configured backends; one it records with
        // another kind refuses the start.
        let configured: Vec<(String, String)> = made
            .iter()
            .map(|(entry, _)| (entry.name.clone(), entry.kind.as_str().to_owned()))
            .collect();
        // Before anything reads the backend of a space, a version, a run or
        // an environment: a closed default refuses the start, the rows of an
        // upgraded database are assigned, and missing backends are noted
        // (C32, C59, C60).
        for line in crate::backend_records::at_start(&store, &config, &configured, now_ms()).await?
        {
            tracing::warn!("{line}");
        }
        // Every unit gets its Hub socket through the wrapper of the backend
        // it runs on.
        let hub_sockets = Arc::new(crate::hub_socket::HubSockets::with_limits(
            crate::hub_socket::SocketLimits {
                total: usize::try_from(config.limits.hub_socket_connections).unwrap_or(usize::MAX),
                ..crate::hub_socket::SocketLimits::default()
            },
        ));
        // C22: the streams a `kubernetes` backend's agents carry for their
        // units' Hub sockets are served here, each with the instance its
        // connection was made for.
        let pinned: Arc<dyn openseat_exec::remote::hub_socket::PinnedHubSocket> =
            Arc::new(crate::hub_socket::Pinned::new(&hub_sockets));
        for entry in remote.iter().map(|parts| &parts.hub_sockets).chain(&served) {
            entry.set(Arc::clone(&pinned));
        }
        let mut named = Vec::new();
        let mut socket_backends = Vec::new();
        for (entry, backend) in made {
            let wrapped = Arc::new(crate::hub_socket::SocketBackend::new(
                backend,
                Arc::clone(&hub_sockets),
            ));
            socket_backends.push((entry.name.clone(), Arc::clone(&wrapped)));
            named.push(Named {
                required: crate::state::exec_protections(&config.required_protections(&entry)),
                name: entry.name,
                backend: wrapped,
            });
        }
        let backends = Arc::new(Backends::new(
            named,
            &config.default_backend().name,
            records,
        )?);
        let events = EventWriter::start(store.clone());
        let sink: Arc<dyn EventSink> = Arc::new(events.clone());
        let observer = Arc::new(crate::safeguards::Observer::new(
            store.clone(),
            Arc::clone(&sink),
            metrics.clone(),
            kinds,
            &config,
        ));
        // A command makes no pod (see `remote_parts`): the backends that
        // run elsewhere are made, and neither probed nor asked for their
        // images, which would each be pods of a cluster and minutes.
        let apart = left_apart(&config, opening);
        // 6.4-J, C96 (3): the epoch is settled while this Hub still holds
        // admission. The Hub that started alone raises the floor here, so a
        // Hub admitted after it takes an epoch of at least that floor; one
        // that could not settle it does not start (its floor might come
        // late and fence a member that joined meanwhile).
        if let Some(lock) = &hub_lock {
            let failed = sweep_gates.settle_epochs().await;
            if lock.alone()
                && let Some((backend, why)) = failed.first()
            {
                return Err(format!(
                    "the epoch of this Hub for the backend `{backend}` cannot be settled ({why}): \
                     this Hub started alone in its copy of the state, and the floor of the fence \
                     at the API must be raised before another Hub starts. Fix the cluster's API \
                     and start the Hub again"
                ));
            }
            for (backend, why) in &failed {
                tracing::warn!(
                    %backend,
                    "the epoch of this Hub cannot be computed yet ({why}); it is tried again at \
                     the next establishment"
                );
            }
            lock.release_admission();
        }
        establish_at_start(
            &backends,
            &observer,
            &apart,
            &of_pods(&config),
            PROBE_DELAYS,
        )
        .await;
        record_images(&backends, &store, &apart).await;
        let signer: Arc<dyn Signer> = Arc::new(keys.signer());
        let mut options = DispatchOptions::from_config(&config.dispatch, &config.limits);
        options.budgets = budgets;
        let dispatcher = Dispatcher::new(
            Arc::clone(&backends),
            clock.clone(),
            Arc::clone(&sink),
            Arc::clone(&signer),
            metrics.clone(),
            options,
        );
        // C37: a build's pod and a maintenance pod of a `kubernetes`
        // backend are counted where its instances and runs are.
        if let Some(parts) = &remote {
            parts.rooms.set(Arc::new(dispatcher.clone()));
        }
        let auth = Auth::new(
            store.clone(),
            Arc::clone(&signer),
            keys.sealer(),
            Arc::clone(&sink),
            auth_clock,
            config::auth_config(&config),
        )
        .map_err(|e| format!("sign-in cannot be set up: {}", e.message))?;
        // Every check decides by the roles in memory, and the work that
        // starts when the Hub recovers (mail, following, rebuilds) is
        // checked too: read them before anything else starts (AC4).
        auth.load_roles()
            .await
            .map_err(|e| format!("cannot read the roles from the database: {}", e.message))?;
        if let Some(metrics) = &metrics {
            auth.set_host_metrics(metrics.clone());
        }
        // A provider that does not fit what the database holds is left out,
        // and the Hub starts: the local administrator must be able to sign in.
        let providers = auth
            .prepare_providers()
            .await
            .map_err(|e| format!("the sign-in providers cannot be checked: {}", e.message))?;
        for provider in &providers {
            if let Some(problem) = &provider.problem {
                tracing::warn!(
                    provider = %provider.id,
                    "the sign-in provider `{}` is not used: {problem}",
                    provider.name
                );
            }
        }
        // A serving Hub works as its member: every deployment and run it
        // writes is stored with the member's id (stage 5, C81).
        let deploy_config = match holding.member() {
            Some(member) => config::deploy_config_for(&config, member.id().as_str()),
            None => config::deploy_config(&config),
        };
        let deployer = Deployer::new(Parts {
            store: Arc::new(store.clone()),
            backends: Arc::clone(&backends),
            dispatcher: dispatcher.clone(),
            registry: Arc::clone(&registry),
            sealer: keys.sealer(),
            events: Arc::clone(&sink),
            clock,
            metrics: metrics.clone(),
            layout: layout.clone(),
            config: deploy_config.clone(),
        });
        register_converters(&config, &deployer);
        // On a database of a cluster the dispatcher asks the store for the
        // places of its instances; on SQLite it decides alone (stage 5,
        // C126(7)).
        let placing = if let Some(member) = holding.member()
            && let Some(placement) =
                crate::placement::placement_for(member.kind(), member.following(), {
                    let member = Arc::downgrade(member);
                    Arc::new(move || {
                        member.upgrade().map_or_else(
                            // A Hub that is going: no member, so no place.
                            || openseat_store::model::NodeId(String::new()),
                            |member| member.id(),
                        )
                    })
                }) {
            // The `placed_pair` setup of the deploy crate's
            // `environment_trees` test copies this callback and the poll of
            // `placement::poll_once`; change them together.
            let stale = {
                let deployer = deployer.clone();
                Arc::new(move |space, _wanted| {
                    let deployer = deployer.clone();
                    tokio::spawn(async move { deployer.converge(space).await });
                })
            };
            let node_salt = member.id().as_str().bytes().fold(0_u64, |hash, byte| {
                hash.wrapping_mul(31).wrapping_add(u64::from(byte))
            });
            dispatcher.place_with(placement, stale);
            // A build for testing clusters may run a space on one node on a
            // backend that has no deadline (the harness has only the process
            // backend). A release has no such build and no such variable:
            // its nodes fail closed (C141(1), piece 5.2d3).
            #[cfg(feature = "test-hooks")]
            if std::env::var_os("OPENSEAT_TEST_ONE_NODE_WITHOUT_DEADLINE")
                .is_some_and(|v| !v.is_empty())
            {
                dispatcher.allow_one_node_without_deadline();
            }
            dispatcher.mix_wait_seed(node_salt);
            deployer.number_specs();
            // What this node publishes of its spaces with each
            // heartbeat (stage 5, piece 5.2c2).
            {
                let dispatcher = dispatcher.clone();
                let deployer = deployer.clone();
                member.publish_with(Arc::new(move |published| {
                    published.spaces = dispatcher.published_spaces();
                    published.can_start = dispatcher.can_start();
                    published.unseen = dispatcher.runs_unseen();
                    published.unavailable = deployer.unavailable_versions();
                }));
            }
            let deployer = deployer.clone();
            let respec: crate::placement::Respec = Arc::new(move |space| {
                let deployer = deployer.clone();
                tokio::spawn(async move { deployer.converge(space).await });
            });
            Some((member.following(), respec))
        } else {
            None
        };
        // From 20 s without a renewal of the lease, no run, firing or instance
        // starts; what runs keeps running and is served (stage 5, C57(3)).
        // The gate does not keep the hold alive: the hold's membership keeps
        // the deployer (its steps of a rejoin), and a start that is refused
        // further down must let go of the database and of the lock.
        let gate = Arc::downgrade(&holding);
        deployer.gate_starts(Arc::new(move || {
            gate.upgrade().is_some_and(|holding| holding.can_work())
        }));
        // A node that drains starts nothing, and still ends the runs it
        // has: their finish and removal pass a gate that it passes
        // (stage 5, piece 5.2e1).
        let winding = Arc::downgrade(&holding);
        deployer.gate_wind_down(Arc::new(move || {
            winding
                .upgrade()
                .is_some_and(|holding| holding.can_wind_down())
        }));
        // A step that is refused because the node drains says so.
        let draining = Arc::downgrade(&holding);
        deployer.gate_draining(Arc::new(move || {
            draining
                .upgrade()
                .and_then(|holding| holding.member().map(|member| member.is_draining()))
                .unwrap_or(false)
        }));
        // What a Hub that was declared gone does when it rejoins (C92).
        if let Some(member) = holding.member() {
            let cancelling = deployer.clone();
            let naming = deployer.clone();
            let joining = deployer.clone();
            let stopping = dispatcher.clone();
            let holding_claims = dispatcher.clone();
            let stopping_held = dispatcher.clone();
            let comparing = dispatcher.clone();
            let letting_go = deployer.clone();
            // The changes the earlier member drove, read at the first step
            // and ended at the third.
            let changes = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = Arc::clone(&changes);
            // Whether this rejoin got a new member row: a refusal before
            // it stops the runs, one after it leaves those taken back.
            let is_member = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (begun, became) = (Arc::clone(&is_member), Arc::clone(&is_member));
            // The rows of this node that the join gave to take back: the
            // membership keeps the steps, so the steps do not keep it.
            let rows = Arc::downgrade(member);
            let holding_store = store.clone();
            let run_grace = config.cluster.run_grace.as_std();
            member.set_rejoin_steps(crate::membership::RejoinSteps {
                hold_claims: Box::new(move || {
                    let dispatcher = holding_claims.clone();
                    Box::pin(async move { dispatcher.pause_claims().await })
                }),
                cancel: Box::new(move |earlier| {
                    begun.store(false, std::sync::atomic::Ordering::SeqCst);
                    let cancelled = cancelling.cancel_member_work();
                    if cancelled > 0 {
                        tracing::warn!(
                            cancelled,
                            "the deployments that the member `{earlier}` drove were cancelled"
                        );
                    }
                    seen.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend(cancelling.changes_under_way());
                }),
                member: Box::new(move |now| naming.set_member(now.as_str())),
                joined: Box::new(move |earlier, now| {
                    let deployer = joining.clone();
                    let dispatcher = stopping_held.clone();
                    let holders = holding_store.clone();
                    let changes =
                        std::mem::take(&mut *changes.lock().unwrap_or_else(|e| e.into_inner()));
                    became.store(true, std::sync::atomic::Ordering::SeqCst);
                    let rows = rows.upgrade().map(|m| m.takes_back()).unwrap_or_default();
                    Box::pin(async move {
                        deployer.set_member(now.as_str());
                        // The comparison of every minute may come at any
                        // moment of the join: a build for testing clusters
                        // makes one here, at the worst.
                        #[cfg(feature = "test-hooks")]
                        if std::env::var_os("OPENSEAT_TEST_COMPARE_AT_REJOIN")
                            .is_some_and(|v| !v.is_empty())
                        {
                            crate::placement::compare_once(&dispatcher).await;
                            tracing::info!("the places were compared in the middle of the join");
                        }
                        // What the earlier member left unfinished is ended
                        // through the new member's handle: its own tasks can
                        // write no end, and its spaces would stay locked
                        // (C116(1)). The housekeeping ends what fails here.
                        match deployer.end_member_work(earlier.as_str(), &changes).await {
                            Ok(ended) if ended.deployments.is_empty() && ended.changes == 0 => {}
                            Ok(ended) => tracing::warn!(
                                deployments = ended.deployments.len(),
                                changes = ended.changes,
                                "what the member `{earlier}` left unfinished was ended"
                            ),
                            Err(e) => tracing::warn!(
                                "what the member `{earlier}` left unfinished could not be ended \
                                 now: {}",
                                e.message
                            ),
                        }
                        let back = deployer.take_back_member(earlier.as_str()).await;
                        if !back.kept.is_empty() || !back.stopped.is_empty() {
                            tracing::info!(
                                kept = back.kept.len(),
                                stopped = back.stopped.len(),
                                "the runs of the member `{earlier}` were taken back"
                            );
                        }
                        // And what still older rows of this node run, which
                        // the join gave to this member (C100, C124(7)).
                        take_back_runs(&deployer, rows.iter().filter(|row| **row != earlier)).await;
                        // The spaces they hold and that are not freed yet
                        // are this member's: their instances are kept. Not
                        // so while the store does not answer: they stop.
                        let me = openseat_store::model::NodeId(now.as_str().to_owned());
                        let mut earlier_rows = rows;
                        if !earlier_rows.contains(&earlier) {
                            earlier_rows.push(earlier);
                        }
                        let take_back = async |within| {
                            let taken = crate::placement::take_back_spaces(
                                &holders,
                                &earlier_rows,
                                &me,
                                within,
                            );
                            if let Err(e) = taken.await {
                                tracing::warn!(
                                    "the spaces this node held could not be taken back: {e}"
                                );
                            }
                        };
                        take_back(run_grace).await;
                        // A space another member holds, or that nobody
                        // does, is not run here: its instances stop before
                        // this member is active (C75, C95), and the step
                        // waits for them to be over. No place is claimed
                        // until then: a claim for a space that nobody holds
                        // would make this member the holder, and the
                        // instance from before the wait would run on.
                        crate::placement::stop_held_elsewhere(&dispatcher, &holders, &me)
                            .await
                            .map_err(|left| {
                                format!(
                                    "{left} instances of spaces another member may hold are not \
                                 stopped yet"
                                )
                            })?;
                        take_back(openseat_deploy::janitor::wait_of(run_grace)).await;
                        // What is kept has the deadline of this member.
                        deployer.renew_deadlines().await;
                        Ok(())
                    })
                }),
                // The places of the instances this node still runs are
                // compared with the entries the succession gave it: those
                // there is room for are kept, the rest stopped newest
                // first, with `space.over_limit`.
                compare: Box::new(move || {
                    let dispatcher = comparing.clone();
                    Box::pin(async move { crate::placement::compare_once(&dispatcher).await })
                }),
                refused: Box::new(move || {
                    let dispatcher = stopping.clone();
                    let deployer = letting_go.clone();
                    let kept = is_member.load(std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async move {
                        // A node that may not rejoin must not go on serving
                        // what another member may run now. A Hub whose join
                        // was refused is no member and can keep no run: it
                        // stops every run it carries and writes no row
                        // (C92, C116(8), C124(8)). One refused later leaves
                        // the runs it took back: they are its new member's.
                        if !kept {
                            let runs = deployer.stop_carried_runs().await;
                            if !runs.is_empty() {
                                tracing::warn!(
                                    runs = runs.len(),
                                    "the runs this node carried were stopped; their records are \
                                     left as they are"
                                );
                            }
                        }
                        let stopped = stop_instances(&dispatcher).await;
                        tracing::warn!(stopped, "this node's instances were stopped");
                    })
                }),
            });
            // A rejoin that happened before the steps were set changed the
            // member without telling the deployer: it is told now.
            deployer.set_member(member.id().as_str());
        }
        // A listed certificate that cannot be used is reported, and the Hub
        // starts: the domains only it covered are not served.
        let certificates = Arc::new(crate::certs::Certificates::read(&config));
        for problem in &certificates.problems {
            tracing::warn!("{problem}");
        }
        let resolver = Arc::new(StoreResolver::new(
            store.clone(),
            deploy_config,
            config.access.max_stale.as_std(),
            ServableDomains {
                upstream: config.content.tls_terminated_upstream,
                certificates: Arc::clone(&certificates),
            },
        ));
        // The client of the integrations needs the TLS provider chosen.
        listener::install_crypto_provider();
        let integrations = Arc::new(
            openseat_integrations::Integrations::new(
                store.clone(),
                keys.sealer(),
                config::integrations_settings(&config)?,
            )
            .map_err(|e| format!("integrations cannot be set up: {e}"))?
            .with_events(Arc::clone(&sink)),
        );
        if let Some(warning) = crate::check::outbound_proxy_warning(&config) {
            tracing::warn!("{warning}");
        }
        // Mail whose settings cannot be used is off, and the Hub starts all
        // the same. Runs still write their rows, which wait and are given up
        // after a day, with `mail.send_failed`: the settings are fixed with a
        // restart, and mail written meanwhile is not lost before then.
        let (mail, sender): (_, Option<Arc<dyn openseat_types::ports::MailSender>>) =
            match config::mail_sender(&config) {
                Some(Ok(sender)) => {
                    let sender = Arc::new(sender);
                    (Some(sender.clone()), Some(sender))
                }
                Some(Err(why)) => {
                    tracing::warn!(
                        "no mail can be sent: {why}; the outbox keeps its rows for 24 hours"
                    );
                    (None, Some(Arc::new(Unusable(why))))
                }
                None => (None, None),
            };
        if let Some(sender) = sender {
            deployer.set_mail(openseat_deploy::MailParts {
                sender,
                recipients: Arc::new(
                    openseat_auth::recipients::StoreRecipients::new(Arc::new(store.clone()))
                        .with_roles(auth.role_view())
                        .with_unverified(!config.email.verified_addresses_only),
                ),
                compose: Arc::new(openseat_mail::compose),
                compose_follow: Arc::new(openseat_mail::compose_follow_failed),
                hub_host: config.server.hub_host.clone(),
                allowed_domains: config.email.allowed_domains.clone(),
                per_space_per_hour: config.limits.mail_per_space_per_hour,
                per_hour: config.limits.mail_per_hour,
            });
        }
        let notifications = crate::notify::Notifications::from_config(&config)
            .map_err(|e| format!("notifications cannot be set up: {e}"))?
            .map(Arc::new);
        if let Some(notifications) = &notifications {
            deployer.set_notifications(openseat_deploy::NotifyParts {
                poster: notifications.poster(),
                hub_host: config.server.hub_host.clone(),
                caps: openseat_store::model::NotifyCaps::STANDARD,
            });
        }
        let upload_limits = crate::api::uploads::UploadLimits::of(&config.limits);
        let app = Arc::new(App {
            bundle_uploads: Arc::new(crate::api::uploads::Uploads::new("bundles", upload_limits)),
            held_uploads: Arc::new(crate::api::uploads::Uploads::new("archives", upload_limits)),
            mail,
            notifications,
            hub_sockets,
            socket_backends,
            sweep_gates,
            starting: std::sync::Mutex::new(starting),
            integrations,
            hub_origin: config::hub_origin(&config),
            // Refuses a start whose dashboard host is an address of a space.
            dashboard: crate::dashboard::Dashboard::open(&config, &store).await?,
            certificates,
            config,
            layout,
            store,
            events,
            auth,
            deployer,
            dispatcher,
            backends,
            registry,
            resolver,
            metrics,
            signer,
            open_addresses: Arc::default(),
            follows: Arc::default(),
            detects: Arc::default(),
            measures: Arc::default(),
            checker,
            safeguards: observer.decided(),
            holding,
            placing,
            hub_lock,
            status_busy: Arc::default(),
            config_file_warning: std::sync::OnceLock::new(),
        });
        app.hub_sockets.attach(&app);
        crate::follow::set_up(&app);
        crate::safeguards::connect_deployer(&app);
        // `detect` and `plan` of the operator's definitions run in a process
        // of their own, at every call.
        app.registry
            .evaluate_operator_types_outside(app.checker.outside());
        // The operator's own content types. A file with a mistake is skipped
        // and reported; the Hub starts all the same, and spaces of a type
        // that is missing keep running from the plans their versions hold.
        if let Err(why) = crate::content_dir::load(&app).await {
            tracing::warn!("the operator's content types are not loaded: {why}");
        }
        Ok(app)
    }
    .await;
    if built.is_err() {
        closing.close().await;
    }
    built
}

/// What answers requests: the API and pages of the Hub host, and the
/// proxy for the hosts of spaces.
pub fn server(app: &Arc<App>) -> Arc<Server> {
    let slots = crate::state::BackendSlots {
        slots: openseat_proxy::DispatcherSlots::new(
            Arc::new(app.dispatcher.clone()),
            Arc::new(BackendConnector(Arc::clone(&app.backends))),
        ),
        store: app.store.clone(),
        backends: Arc::clone(&app.backends),
        respec: app.placing.as_ref().map(|(_, respec)| Arc::clone(respec)),
        respecced: Default::default(),
    };
    let proxy = ProxyService::with_slots(
        Arc::new(slots),
        app.auth.decider(),
        Arc::clone(&app.signer),
        app.resolver.clone(),
        ProxyConfig::from_config(&app.config)
            .with_hub_origin(crate::config::hub_origin(&app.config)),
        app.metrics.clone(),
    );
    // A script or a document has no instance: the proxy serves what its
    // last run published.
    proxy.serve_outputs(Arc::new(app.deployer.outputs()));
    proxy.close_with(Arc::clone(&app.open_addresses));
    // Behind Traefik with several replicas the balancer's cookie holds the
    // value the Hub computes for a replica (piece 6.3-C, C63).
    if let Some(route) = crate::sticky::start(app) {
        proxy.route_with(route);
    }
    Arc::new(Server {
        router: api::router(Arc::clone(app)),
        proxy,
        health: listener::health_of(app),
        app: Arc::clone(app),
    })
}

/// Puts right what a Hub that stopped half-way left, and takes the
/// instances that kept running back into service.
pub async fn recover(app: &App) -> Result<(), String> {
    // The start is over with this recovery, however it ends.
    let _starting = app
        .starting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    // No deployment starts before the deployer asks the Hub about
    // `public` spaces (C50).
    if !app.deployer.has_public_check() {
        return Err("the deployer has no check of public spaces".into());
    }
    // The deployments that this start's join ended in the database with
    // the member that drove them get the rest of their end here: the
    // recovery below finds them finished (C120(3)). The join's answer is
    // a help only: the recovery asks the logs for every end that is still
    // owed, so a start that was refused or killed after its join loses
    // none (C121(1)). An end that cannot be written does not end the
    // start.
    let ended = match app.holding.member() {
        Some(member) => member.take_ended_deployments(),
        None => Vec::new(),
    };
    let ended = app.deployer.write_ends(&ended).await;
    let report = app
        .deployer
        .recover()
        .await
        .map_err(|e| format!("cleaning up after the last run failed: {}", e.message))?;
    if !ended.is_empty()
        || !report.deployments.is_empty()
        || !report.ends.is_empty()
        || report.changes > 0
        || report.environments > 0
    {
        tracing::warn!(
            deployments = ended.len() + report.deployments.len() + report.ends.len(),
            changes = report.changes,
            environments = report.environments,
            temp_dirs = report.temp_dirs,
            "the Hub stopped while work was in progress; it is marked `deploy.interrupted`"
        );
    }
    // The Hub sockets of runs that went on while no Hub looked are bound
    // again in the directories the runs see. Those of runs whose backend
    // is not configured are kept by every sweep.
    let unplaced = bind_running_runs(app).await;
    // A start that found earlier rows of its node ended, and not freed yet,
    // takes back the spaces they hold (C100): their instances are kept.
    let run_grace = app.config.cluster.run_grace.as_std();
    if let (Some((store, _)), Some(member)) = (&app.placing, app.holding.member()) {
        crate::placement::take_back_spaces(store, &member.takes_back(), &member.id(), run_grace)
            .await
            .map_err(|e| format!("taking back the spaces of this node failed: {e}"))?;
    }
    // What the succession and the taking back gave this member, before a
    // run it takes or an instance it starts can add to it (C75, C95).
    let had = match (&app.placing, app.holding.member()) {
        (Some((store, _)), Some(member)) => Some(Arc::new(
            crate::placement::HadPlaces::read(store, member.id())
                .await
                .map_err(|e| format!("reading the places of this node failed: {e}"))?,
        )),
        _ => None,
    };
    // A start that found earlier rows of its node ended while the host
    // lived takes back what they still run, the oldest first (C100),
    // before the runs are taken up and before any run starts (C124(7)).
    if let Some(member) = app.holding.member() {
        take_back_runs(&app.deployer, member.takes_back().iter()).await;
    }
    // Runs go on while no Hub looks. Those found going are watched
    // again, those that ended meanwhile are recorded with how they ended,
    // and those that wait are started when their turn comes.
    let runs = app
        .deployer
        .resume_runs()
        .await
        .map_err(|e| format!("taking up the runs of the last Hub failed: {}", e.message))?;
    if !runs.watched.is_empty() || !runs.abandoned.is_empty() || runs.waiting > 0 {
        tracing::info!(
            watched = runs.watched.len(),
            abandoned = runs.abandoned.len(),
            waiting = runs.waiting,
            stopped = runs.stopped.len(),
            unknown = runs.unknown.len(),
            "runs of the last Hub were taken up"
        );
    }
    // What runs that are over left in `runs/`: a Hub or a host that
    // stopped at the wrong moment leaves such directories.
    sweep_runs(app).await;
    // What fetches of a Git source cut short by a stop left behind.
    let swept = tokio::task::spawn_blocking({
        let tmp = app.layout.data_dir().join("tmp");
        move || openseat_integrations::WorkDir::sweep(&tmp)
    })
    .await
    .unwrap_or(0);
    if swept > 0 {
        tracing::info!(swept, "work directories of fetches cut short were removed");
    }
    app.deployer
        .load_outputs()
        .await
        .map_err(|e| format!("reading what the spaces serve failed: {}", e.message))?;
    app.deployer.start_scheduler();
    app.deployer.start_outbox();
    app.deployer.start_notifier();
    app.deployer.start_follower();
    start_janitor(app).await;
    let specs = app
        .deployer
        .wanted_specs()
        .await
        .map_err(|e| format!("reading what the spaces should run failed: {}", e.message))?;
    for space in &specs.platform_changed {
        tracing::warn!(%space, "the space's environment was built for another platform; deploy it again");
    }
    // A space whose spec cannot be read is held: its instances are left
    // running, and none is stopped because a record is missing.
    for (space, error) in &specs.failed {
        tracing::warn!(
            %space,
            "what the space should run cannot be read: {}. Its running instances are left \
             alone until it can be read.",
            error.message
        );
    }
    let held_spaces = specs.failed.iter().map(|(space, _)| *space).collect();
    // A backend that cannot be reached now (its helper is not running)
    // does not keep the Hub from serving its API, nor the spaces of the
    // other backends: its spaces are held, and its adoption is tried
    // again until it lists. Deployments to it fail meanwhile.
    //
    // Among several nodes no place is claimed until the instances of
    // spaces on one node that were freed since this node had them are
    // stopped: a claim would make this member the holder, and the instance
    // would run on (C75, C95).
    let claims = match &had {
        Some(_) => Some(app.dispatcher.pause_claims().await),
        None => None,
    };
    let (held, adopted) = adopt(app, specs.wanted, held_spaces, &unplaced)
        .await
        .map_err(|e| format!("adopting the running instances failed: {}", e.message))?;
    stop_not_had(app, had.as_deref(), &adopted).await?;
    // What the earlier rows hold still, whose instances' deadline has
    // passed, is this member's now that none of them runs. While a backend
    // does not list, what it runs is not known: the spaces wait for their
    // freeing then.
    if let (Some((store, _)), Some(member), true) =
        (&app.placing, app.holding.member(), held.is_empty())
    {
        let wait = openseat_deploy::janitor::wait_of(run_grace);
        if let Err(e) =
            crate::placement::take_back_spaces(store, &member.takes_back(), &member.id(), wait)
                .await
        {
            tracing::warn!("the spaces this node held could not all be taken back: {e}");
        }
    }
    drop(claims);
    // What was kept has the deadline of this member.
    app.deployer.renew_deadlines().await;
    // Waiting runs are started only now. A run of a space on one node
    // makes this member its holder: before the stop above it would do so
    // beside an instance of before, which a Hub that ended there and was
    // started again would then take for its own (C75).
    app.deployer.start_runner();
    // Said once: each start of such a space is refused with the cause.
    match app.deployer.spaces_without_environment().await {
        Ok(without) if without.is_empty() => {}
        Ok(without) => tracing::warn!(
            spaces = without.len(),
            "{} without their environment on this node: they are not served until a new \
             deployment builds it, or `openseat admin rebuild --all` for all of them",
            crate::check::count_of_spaces(without.len())
        ),
        Err(e) => tracing::warn!(
            "whether every space has its environment is not known: {}",
            e.message
        ),
    }
    // Only now: before the adoption a volume looks unused while the instance
    // that writes to it still runs. A backend that is held does not wait for
    // this: the volumes of the other backends are looked after, except those
    // that a space had before (a row of a former user), since what may run
    // unseen may still use them.
    // With galaxies turned off there is none: the start was refused otherwise.
    if app.config.galaxies.enabled {
        app.deployer.start_volumes();
    }
    // What was adopted has its places asked for now: those that find none
    // are stopped, newest first (C99), and the poll for spaces below
    // their minimum begins.
    if let Some((store, respec)) = &app.placing {
        crate::placement::compare_once(&app.dispatcher).await;
        crate::placement::start(app.dispatcher.clone(), store.clone(), Arc::clone(respec));
        // The numbers of the spaces this node has instances of are read
        // every `cluster.poll_interval` (stage 5, piece 5.2c2).
        app.deployer
            .start_converging(app.config.cluster.poll_interval.as_std());
    }
    if !held.is_empty() {
        let dispatcher = app.dispatcher.clone();
        let store = app.store.clone();
        let member = app.holding.member().map(Arc::downgrade);
        let sockets: Vec<_> = app
            .socket_backends
            .iter()
            .filter(|(name, _)| held.contains(name))
            .map(|(_, sockets)| Arc::clone(sockets))
            .collect();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(ADOPT_RETRY).await;
                let (report, claims) = dispatcher.adopt_held_paused().await;
                for (name, why) in &report.held {
                    tracing::warn!(backend = %name, "adoption failed again: {why}");
                }
                // As at the start: nothing is claimed until what this node
                // may not keep is stopped, however often that is tried.
                if let (Some(had), true) = (&had, claims.is_some()) {
                    let adopted = taken_over(&report);
                    while let Some(member) = member.as_ref().and_then(Weak::upgrade) {
                        let me = member.id();
                        drop(member);
                        let stopped = crate::placement::stop_adopted_not_had(
                            &dispatcher,
                            &store,
                            had,
                            &me,
                            &adopted,
                        );
                        match stopped.await {
                            Ok(()) => break,
                            Err(why) => tracing::error!("{why}; it is tried again"),
                        }
                        tokio::time::sleep(ADOPT_RETRY).await;
                    }
                    drop(claims);
                    crate::placement::compare_once(&dispatcher).await;
                }
                if dispatcher.held_backends().is_empty() {
                    tracing::info!(spaces = report.spaces, "instances adopted");
                    for sockets in &sockets {
                        sweep_hub_sockets(sockets, &unplaced).await;
                    }
                    return;
                }
            }
        });
    }
    // A rebuild that the last Hub left running goes on with its next
    // space (stage 4, C41).
    app.deployer.resume_rebuild().await.map_err(|e| {
        format!(
            "taking up the rebuild of the last Hub failed: {}",
            e.message
        )
    })?;
    Ok(())
}

/// Takes back what earlier members of this node still run on this host:
/// each run is moved to this member and watched again, or stopped where
/// it is this member's no more (C83, C100).
async fn take_back_runs<'a, S: openseat_store::repo::Store + 'static>(
    deployer: &openseat_deploy::Deployer<S>,
    rows: impl Iterator<Item = &'a openseat_store::model::NodeId>,
) {
    for earlier in rows {
        let back = deployer.take_back_member(earlier.as_str()).await;
        tracing::info!(
            kept = back.kept.len(),
            stopped = back.stopped.len(),
            "what the earlier member `{earlier}` of this node still runs was taken back"
        );
    }
}

/// What a member does for the cluster beside its own work (stage 5,
/// piece 5.2a3): on PostgreSQL, the janitor, with the times of
/// `[cluster]`. On SQLite there is no janitor: the one Hub's join cleans
/// every other row (C106).
async fn start_janitor(app: &App) {
    let Some(member) = app.holding.member() else {
        return;
    };
    if member.kind() == openseat_store::DatabaseKind::Postgres {
        let view: Arc<dyn openseat_deploy::janitor::MemberView> = member.clone();
        let given = given_pods(app);
        openseat_deploy::janitor::start(
            &app.deployer,
            view,
            openseat_deploy::janitor::Times {
                node_timeout: app.config.cluster.node_timeout.as_std(),
                run_grace: app.config.cluster.run_grace.as_std(),
            },
            Some(match &given {
                Some(given) => GivenPods::after_clean(given),
                None => given_to_none(),
            }),
            given.as_ref().map(|given| GivenPods::before_lose(given)),
        );
        // The deployer keeps this closure, and the membership keeps the
        // deployer (its steps of a rejoin): a strong hold on the
        // membership here would be a cycle that keeps the member's lock
        // and database after the Hub is dropped. A member that is gone
        // has sent no heartbeat, which is the zero time.
        let beat = Arc::downgrade(member);
        openseat_deploy::deadlines::start(
            &app.deployer,
            Arc::new(move || {
                beat.upgrade()
                    .map_or(std::time::Duration::ZERO, |member| member.beat_sent_at())
            }),
            app.config.cluster.run_grace.as_std(),
        );
    }
}

/// What the janitor tells of the members it cleaned, where backends run
/// their instances elsewhere (pods): the cleaning gave this member the
/// rows of their pods (C34), and this member adopts those instances, which
/// its placement then keeps or stops, as a rejoin's; and it takes over
/// their running runs on those backends, whose pods' rows pass with the
/// runs (stage 6, piece 6.3-A). What cannot be taken up at once is tried
/// again until it is. Nothing of the kind is kept by a clock of its own.
fn given_pods(app: &App) -> Option<Arc<GivenPods>> {
    let backends: Vec<String> = kinds::entries(&app.config)
        .into_iter()
        .filter(|entry| kinds::runs_elsewhere(entry))
        .map(|entry| entry.name.clone())
        .collect();
    if backends.is_empty() {
        return None;
    }
    Some(given_pods_over(app, backends))
}

/// What the janitor's hook does with a run a gone member left going
/// ([`GivenPods::before_lose`]) while this Hub runs, over the backends
/// `elsewhere` (whose instances run elsewhere): the run is moved to this
/// member, its Hub socket bound again on its backend and its end watched
/// here (C77 (5)). The Hub's janitor names its configured `kubernetes`
/// entries; a test names a backend it gave the Hub. A run of another
/// backend is [`openseat_deploy::TakeOver::No`]; a backend the store did
/// not tell is `Unknown`.
pub async fn take_over_left_run(
    app: &App,
    run: &openseat_store::model::Run,
    elsewhere: &[&str],
) -> openseat_deploy::TakeOver {
    let given = given_pods_over(app, elsewhere.iter().map(|n| (*n).to_owned()).collect());
    match given.backend_of(run).await {
        Ok(Some(name)) => given.take_over(run, &name).await,
        Ok(None) => openseat_deploy::TakeOver::No,
        Err(()) => openseat_deploy::TakeOver::Unknown,
    }
}

fn given_pods_over(app: &App, backends: Vec<String>) -> Arc<GivenPods> {
    Arc::new(GivenPods {
        dispatcher: app.dispatcher.clone(),
        deployer: app.deployer.clone(),
        store: app.store.clone(),
        sockets: app
            .socket_backends
            .iter()
            .filter(|(name, _)| backends.contains(name))
            .map(|(name, sockets)| (name.clone(), Arc::clone(sockets)))
            .collect(),
        backends,
        places: app.placing.is_some(),
        pending: std::sync::Mutex::new(HashSet::new()),
        alone: tokio::sync::Mutex::new(()),
        retrying: std::sync::atomic::AtomicBool::new(false),
        warned: std::sync::Mutex::new(HashSet::new()),
    })
}

/// What the janitor tells after a cleaning where no backend runs its
/// instances elsewhere: nothing can be adopted, so pods a cleaning gave
/// (rows of a remote backend this Hub does not configure) are told of
/// loudly, not dropped without a word (6.3-A, L3).
fn given_to_none() -> openseat_deploy::janitor::AfterClean {
    Arc::new(
        |cleaned: Vec<(openseat_store::model::NodeId, Vec<InstanceId>)>| {
            for (member, given) in cleaned {
                if !given.is_empty() {
                    tracing::error!(
                        member = %member,
                        pods = given.len(),
                        "a cleaning gave this member pods of a backend it does not configure: \
                         they run on and no Hub of this configuration looks after them; \
                         configure their backend here, or end them"
                    );
                }
            }
        },
    )
}

/// How long [`GivenPods`] waits before it tries again to take up what a
/// cleaning gave and it could not take up.
const GIVEN_AGAIN: Duration = Duration::from_secs(30);

/// What [`given_pods`] takes up with.
struct GivenPods {
    dispatcher: Dispatcher,
    deployer: openseat_deploy::Deployer<HubStore>,
    store: HubStore,
    /// The Hub sockets of the backends among `backends` that have them.
    sockets: Vec<(String, Arc<crate::hub_socket::SocketBackend>)>,
    /// The configured backends that run their instances elsewhere.
    backends: Vec<String>,
    places: bool,
    /// The rows cleanings gave this member that are not taken up yet. A
    /// row is taken up once its instance is adopted (or stopped), or once
    /// no backend lists it as this member's any more. Should this process
    /// end first, a later member of this node takes the rows: they carry
    /// its name (C34).
    ///
    /// `Dispatcher::runs_unseen` does not count them: no backend that runs
    /// its instances elsewhere has volumes (`Backend::volume_support`). One
    /// that gets them must count here first, or a volume is given to
    /// another writer while such a pod still writes.
    pending: std::sync::Mutex<HashSet<InstanceId>>,
    /// One taking up at a time: a second waits and finds what the first
    /// adopted known.
    alone: tokio::sync::Mutex<()>,
    /// Whether a task tries again later.
    retrying: std::sync::atomic::AtomicBool,
    /// The given rows of a backend this Hub does not configure that were
    /// told of once.
    warned: std::sync::Mutex<HashSet<InstanceId>>,
}

impl GivenPods {
    /// What the janitor tells after each pass that cleaned members.
    fn after_clean(this: &Arc<Self>) -> openseat_deploy::janitor::AfterClean {
        let this = Arc::clone(this);
        Arc::new(
            move |cleaned: Vec<(openseat_store::model::NodeId, Vec<InstanceId>)>| {
                let this = Arc::clone(&this);
                tokio::spawn(async move {
                    let members: Vec<_> = cleaned.iter().map(|(id, _)| id.clone()).collect();
                    this.pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend(cleaned.into_iter().flat_map(|(_, given)| given));
                    {
                        let _alone = this.alone.lock().await;
                        this.take_over_runs(&members).await;
                    }
                    Self::take_up_until_done(&this).await;
                });
            },
        )
    }

    /// What the janitor asks before it records lost a run a member left
    /// going: such a run on a backend that runs elsewhere is taken over,
    /// as at its member's cleaning, since its pod goes on; while that
    /// cannot be told, the run is left for a later pass. Any other run is
    /// lost as before.
    fn before_lose(this: &Arc<Self>) -> openseat_deploy::janitor::BeforeLose {
        let this = Arc::clone(this);
        Arc::new(move |run| {
            let this = Arc::clone(&this);
            Box::pin(async move {
                use openseat_deploy::janitor::LeftRun;
                match this.backend_of(&run).await {
                    Ok(Some(name)) => match this.take_over(&run, &name).await {
                        openseat_deploy::TakeOver::Taken(_) => LeftRun::TakenOver,
                        // Ended or taken by another: the janitor's write is
                        // conditioned on the row and changes nothing then.
                        openseat_deploy::TakeOver::No => LeftRun::Lose,
                        openseat_deploy::TakeOver::Unknown => LeftRun::Later,
                    },
                    Ok(None) => LeftRun::Lose,
                    Err(()) => LeftRun::Later,
                }
            })
        })
    }

    /// The backend among `backends` that `run` is on: `Ok(None)` for a
    /// run of another backend, `Err` when the store did not say.
    async fn backend_of(&self, run: &openseat_store::model::Run) -> Result<Option<String>, ()> {
        let recorded = match self.store.run_backend(run.id).await {
            Ok(None) => self.store.space_backend(run.space_id).await,
            other => other,
        };
        match recorded {
            Ok(Some(name)) if self.backends.contains(&name) => Ok(Some(name)),
            Ok(_) => Ok(None),
            Err(e) => {
                tracing::warn!(run = %run.id, "the run's backend cannot be read: {e}");
                Err(())
            }
        }
    }

    /// Moves `run` to this member, binds its Hub socket on `backend` and
    /// watches its end here.
    async fn take_over(
        &self,
        run: &openseat_store::model::Run,
        backend: &str,
    ) -> openseat_deploy::TakeOver {
        let answer = self.deployer.take_over_run(run).await;
        if let openseat_deploy::TakeOver::Taken(taken) = &answer {
            if let (Some((_, sockets)), Some(instance)) = (
                self.sockets.iter().find(|(n, _)| n == backend),
                &taken.instance_id,
            ) {
                sockets
                    .adopt_all(&[(taken.space_id, instance.clone(), taken.version_id)])
                    .await;
            }
            tracing::info!(
                run = %taken.id,
                from = %run.node_id,
                "a run of a member that is gone is taken over"
            );
            self.deployer.watch_taken((**taken).clone()).await;
        }
        answer
    }

    /// Takes over the running runs of `cleaned` on the backends that run
    /// elsewhere. A run that cannot be taken over now is offered again by
    /// the janitor before it would be lost ([`GivenPods::before_lose`]).
    /// A run of another backend is left to the rules of stage 5: its
    /// process went with its member.
    async fn take_over_runs(&self, cleaned: &[openseat_store::model::NodeId]) {
        let runs = match openseat_store::repo::RunRepo::list_unfinished_runs(&self.store).await {
            Ok(runs) => runs,
            Err(e) => {
                tracing::warn!(
                    "the runs cannot be read, so the runs of the members that were cleaned are \
                     taken over later: {e}"
                );
                return;
            }
        };
        for run in runs {
            if run.state != openseat_types::api::runs::RunState::Running
                || run.instance_id.is_none()
                || !cleaned.iter().any(|id| id.as_str() == run.node_id)
            {
                continue;
            }
            if let Ok(Some(name)) = self.backend_of(&run).await {
                self.take_over(&run, &name).await;
            }
        }
    }

    /// Takes up what is pending, and while anything is left, again after
    /// [`GIVEN_AGAIN`], in one task at a time.
    async fn take_up_until_done(this: &Arc<Self>) {
        use std::sync::atomic::Ordering;
        if !this.take_up().await || this.retrying.swap(true, Ordering::SeqCst) {
            return;
        }
        // The task holds no strong hold: it ends with the Hub, or once
        // its dispatcher is shut down, whatever is left.
        let weak = Arc::downgrade(this);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(GIVEN_AGAIN).await;
                let Some(this) = weak.upgrade() else { return };
                if this.dispatcher.is_shut_down() {
                    return;
                }
                if this.take_up().await {
                    continue;
                }
                this.retrying.store(false, Ordering::SeqCst);
                // Given meanwhile, and missed by a caller that saw this
                // task still trying.
                if !this.left().is_empty() && !this.retrying.swap(true, Ordering::SeqCst) {
                    continue;
                }
                return;
            }
        });
    }

    fn left(&self) -> HashSet<InstanceId> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Adopts the pending rows that the backends list of this member and
    /// its dispatcher does not know, and gives the adopted their places
    /// at once. Whether anything is left to take up.
    async fn take_up(&self) -> bool {
        let _alone = self.alone.lock().await;
        let ids = self.left();
        if ids.is_empty() {
            return false;
        }
        let specs = match self.deployer.wanted_specs().await {
            Ok(specs) => specs,
            Err(e) => {
                tracing::warn!(
                    "what the spaces should run cannot be read, so the pods of the members that \
                     were cleaned are adopted later: {}",
                    e.message
                );
                return true;
            }
        };
        let report = self
            .dispatcher
            .adopt_given(&self.backends, specs.wanted, &ids)
            .await;
        for (name, why) in &report.held {
            tracing::warn!(
                backend = %name,
                "the pods given by a cleaning cannot be listed, and are adopted later: {why}"
            );
        }
        // Taken up: adopted, or known to the dispatcher already. Any
        // other id stays pending until the store shows its row closed,
        // gone or another member's: one of a backend that could not list,
        // one whose stop failed at adoption, one of a backend this Hub
        // does not configure (6.3-A, L3).
        let mut done: HashSet<InstanceId> = report
            .ready
            .iter()
            .chain(&report.starting)
            .chain(&report.draining)
            .chain(&report.kept)
            .cloned()
            .collect();
        let me = self.deployer.node_id();
        for id in ids
            .iter()
            .filter(|id| !done.contains(*id))
            .cloned()
            .collect::<Vec<_>>()
        {
            match openseat_store::repo::RemoteRepo::remote_instance(&self.store, &id).await {
                Ok(None) => {
                    done.insert(id);
                }
                Ok(Some(row))
                    if row.state == openseat_types::remote::RemoteState::Closed
                        || row.member_id != me =>
                {
                    done.insert(id);
                }
                Ok(Some(row)) => {
                    if !self.backends.contains(&row.backend)
                        && self
                            .warned
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(id.clone())
                    {
                        tracing::error!(
                            instance = %id,
                            backend = %row.backend,
                            "a cleaning gave this member the pod of a backend it does not \
                             configure: the pod runs on and no Hub of this configuration \
                             looks after it; configure the backend `{}` here, or end the pod",
                            row.backend
                        );
                    }
                }
                Err(e) => tracing::warn!(
                    instance = %id,
                    "the row of a pod a cleaning gave cannot be read; it is tried again: {e}"
                ),
            }
        }
        let left = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.retain(|id| !done.contains(id));
            pending.len()
        };
        let adopted = report.ready.len() + report.starting.len() + report.draining.len();
        if adopted > 0 || !report.stopped.is_empty() {
            tracing::info!(
                adopted,
                stopped = report.stopped.len(),
                left,
                "the pods of members that are gone were taken up"
            );
        }
        if self.places {
            crate::placement::compare_once(&self.dispatcher).await;
        }
        left > 0
    }
}

/// Binds the Hub socket of every run the store says is running that this
/// start takes up (as [`openseat_deploy::Deployer::resume_runs`] does).
/// Returns the units of runs that could not be placed on a configured
/// backend, and those of runs another member takes up: their directories
/// are kept by the sweeps, as the runs may still go.
///
/// A run whose version is recorded on no backend (a row of an upgraded
/// installation that is not assigned yet) is bound on the backend that
/// lists its directory, if one does: that is a fact of the backend, as an
/// instance's listing is, not a guess.
async fn bind_running_runs(app: &App) -> HashSet<InstanceId> {
    let mut unplaced = HashSet::new();
    let runs = match openseat_store::repo::RunRepo::list_unfinished_runs(&app.store).await {
        Ok(runs) => runs,
        Err(e) => {
            tracing::warn!("the runs whose Hub sockets to bind cannot be read: {e}");
            return unplaced;
        }
    };
    // Among several members the socket of a run is bound by the member
    // that takes the run up, by the rule `resume_runs` takes it up by:
    // the runs of this member and of the earlier members of this node,
    // never those of another live member or of another node's ended one
    // (C74, C75). The run's holder and its socket's are then one.
    let taken_up = match app.deployer.runs_taken_up().await {
        Ok(taken_up) => taken_up,
        Err(e) => {
            tracing::warn!("the members cannot be read, so no run's Hub socket is bound: {e}");
            return unplaced;
        }
    };
    // The units to adopt, gathered per backend first: each backend lists
    // its directories once for all of them (a remote kind reads its rows).
    let mut per_backend: Vec<Vec<(SpaceId, InstanceId, VersionId)>> =
        vec![Vec::new(); app.socket_backends.len()];
    for run in runs {
        if !taken_up.takes(&run.node_id) {
            // Another member's run: its place is not this start's to
            // remove either.
            if let Some(instance) = &run.instance_id {
                unplaced.insert(instance.clone());
            }
            continue;
        }
        if run.state == openseat_types::api::runs::RunState::Running
            && let Some(instance) = &run.instance_id
        {
            // On the backend of the run's version, and no other; for the
            // render of a deployment whose version was never stored, its
            // space's.
            let recorded = match app.store.run_backend(run.id).await {
                Ok(None) => app.store.space_backend(run.space_id).await,
                other => other,
            };
            let unit = (run.space_id, instance.clone(), run.version_id);
            let name = match recorded {
                Ok(Some(name)) => name,
                Ok(None) => {
                    for units in &mut per_backend {
                        units.push(unit.clone());
                    }
                    unplaced.insert(instance.clone());
                    continue;
                }
                Err(e) => {
                    tracing::warn!(run = %run.id, "the run's backend cannot be read: {e}");
                    unplaced.insert(instance.clone());
                    continue;
                }
            };
            match app.socket_backends.iter().position(|(n, _)| *n == name) {
                Some(i) => per_backend[i].push(unit),
                None => {
                    tracing::warn!(
                        run = %run.id,
                        "the run is on the backend `{name}`, which is not configured; its Hub \
                         socket is not bound, and its directory is kept"
                    );
                    unplaced.insert(instance.clone());
                }
            }
        }
    }
    for ((_, sockets), units) in app.socket_backends.iter().zip(&per_backend) {
        sockets.adopt_all(units).await;
    }
    unplaced
}

/// Removes the Hub socket directories no unit uses, once every unit that
/// runs was adopted. Those of `kept` stay.
async fn sweep_hub_sockets(sockets: &crate::hub_socket::SocketBackend, kept: &HashSet<InstanceId>) {
    let removed = sockets.sweep(kept).await;
    if removed > 0 {
        tracing::info!(
            removed,
            "Hub socket directories of units that ended were removed"
        );
    }
}

/// The instances an adoption put on this node's books.
fn taken_over(report: &openseat_dispatch::AdoptionReport) -> HashSet<InstanceId> {
    [&report.ready, &report.starting, &report.draining]
        .into_iter()
        .flatten()
        .cloned()
        .collect()
}

/// [`crate::placement::stop_adopted_not_had`] at the start. An error ends
/// the start, as it ends a rejoin.
async fn stop_not_had(
    app: &App,
    had: Option<&crate::placement::HadPlaces>,
    adopted: &HashSet<InstanceId>,
) -> Result<(), String> {
    let (Some(had), Some(member)) = (had, app.holding.member()) else {
        return Ok(());
    };
    crate::placement::stop_adopted_not_had(&app.dispatcher, &app.store, had, &member.id(), adopted)
        .await
}

/// Adopts per backend. Returns the backends that could not list: their
/// spaces are held, and their Hub socket directories are left alone. And
/// the instances that were adopted.
async fn adopt(
    app: &App,
    wanted: Vec<(SpaceId, WantedSpec)>,
    held_spaces: Vec<SpaceId>,
    unplaced: &HashSet<InstanceId>,
) -> openseat_types::Result<(Vec<String>, HashSet<InstanceId>)> {
    let adopted = app.dispatcher.adopt_with(wanted, held_spaces).await?;
    let held: Vec<String> = adopted.held.iter().map(|(name, _)| name.clone()).collect();
    for (name, why) in &adopted.held {
        tracing::error!(
            backend = %name,
            "the running instances could not be adopted: {why}. Spaces do not serve until the \
             backend answers; trying again every {} seconds.",
            ADOPT_RETRY.as_secs()
        );
    }
    for (name, sockets) in &app.socket_backends {
        if !held.contains(name) {
            sweep_hub_sockets(sockets, unplaced).await;
        }
    }
    tracing::info!(
        spaces = adopted.spaces,
        ready = adopted.ready.len(),
        starting = adopted.starting.len(),
        draining = adopted.draining.len(),
        stopped = adopted.stopped.len(),
        kept = adopted.kept.len(),
        held = held.len(),
        "instances adopted"
    );
    Ok((held, taken_over(&adopted)))
}

/// One round of the hourly clean-up.
/// Removes the directories of runs that are over and says what it did.
/// A failure is logged and tried again by the next sweep.
async fn sweep_runs(app: &App) {
    match app.deployer.sweep_runs().await {
        Ok(report) => {
            if !report.removed.is_empty() || report.postponed > 0 {
                tracing::info!(
                    removed = report.removed.len(),
                    postponed = report.postponed,
                    "directories of runs that are over were removed"
                );
            }
            for (run, why) in &report.failed {
                tracing::warn!(
                    "the directory of run {run} could not be removed: {why}. The next \
                     clean-up tries again."
                );
            }
            if report.unknown > 0 {
                tracing::warn!(
                    entries = report.unknown,
                    "the runs directory holds entries that are not runs; they are left alone"
                );
            }
        }
        Err(e) => tracing::warn!(
            "looking for directories of ended runs failed: {}",
            e.message
        ),
    }
}

/// Tries again the environment keys held because they could not be put
/// right, each once its pause has passed, without an end (C129(1)). The
/// set of backends logs each key put right and each failure.
pub async fn heal_held(app: &App) {
    // A heal builds: a Hub that may not work starts no build (C57(3)).
    if !app.holding.can_work() {
        return;
    }
    let _healed = app.backends.heal_held().await;
}

/// Starts what watches this node's data directory (stage 5, piece
/// 5.2b1): the task that finds the directory stuck, tries a small write
/// while it is, and reads what the other members publish for `/ready`.
/// Not on SQLite. The witness of joining members runs since the join;
/// the tasks end when the member leaves.
fn start_shared_tasks(app: &Arc<App>) {
    if let Some(member) = app.holding.member() {
        crate::shared::start_tasks(member);
        // The logs of this node's instances, from memory (C72).
        let of = Arc::downgrade(app);
        let instances = move || {
            let Some(app) = of.upgrade() else {
                return Vec::new();
            };
            let mut logs = Vec::new();
            for space in app.dispatcher.spaces() {
                let Some(status) = app.dispatcher.status(space) else {
                    continue;
                };
                for instance in status.instances {
                    if !instance.state.is_terminal() {
                        logs.push(instance_log(&app.layout, &instance.id));
                    }
                }
            }
            logs
        };
        let written = vec![app.layout.build_logs(), app.layout.run_logs()];
        crate::shared::start_log_syncer(member, instances, written);
    }
}

pub async fn housekeeping(app: &App) {
    // The clean-up removes remains and runs each backend's own clean-up:
    // steps on backends, which a Hub that may not work does not begin
    // (C58(2)); each step asks again in the backends' set.
    if !app.holding.can_work() {
        return;
    }
    let report = app.deployer.run_once(now_ms()).await;
    tracing::info!(?report, "clean-up done");
    // A space's lock whose commit landed after this Hub gave it up
    // (C56(7)).
    match app.deployer.release_undriven_locks().await {
        Ok(0) => {}
        Ok(released) => tracing::warn!(released, "deployments that nothing drove were ended"),
        Err(e) => tracing::warn!(
            "deployments that nothing drives were not looked for: {}",
            e.message
        ),
    }
    sweep_runs(app).await;
    if let Err(e) = app.auth.sweep().await {
        tracing::warn!("removing expired sessions failed: {}", e.message);
    }
    app.integrations.sweep(now_ms()).await;
    heal_held(app).await;
    // Each kind's own clean-up: the `process` kind rotates its
    // instances' logs.
    for (name, done) in app.backends.housekeeping_all().await {
        if let Err(e) = done {
            tracing::warn!(backend = %name, "the backend's own clean-up failed: {}", e.message);
        }
    }
}

/// Follows the log file of every running instance and hands its lines to
/// telemetry, with the space, version and instance they belong to. Runs
/// only when a collector is configured.
async fn export_instance_logs(app: Arc<App>, tail: Arc<LogTail>) {
    let mut followed: HashMap<InstanceId, PathBuf> = HashMap::new();
    let mut names: HashMap<SpaceId, String> = HashMap::new();
    // Instances met at start were exported by the Hub that ran before.
    let mut start = StartAt::End;
    loop {
        let mut live = HashSet::new();
        for space in app.dispatcher.spaces() {
            let Some(status) = app.dispatcher.status(space) else {
                continue;
            };
            for instance in status.instances {
                if instance.state.is_terminal() {
                    continue;
                }
                live.insert(instance.id.clone());
                if followed.contains_key(&instance.id) {
                    continue;
                }
                let name = match names.get(&space) {
                    Some(name) => name.clone(),
                    None => {
                        let Ok(Some(found)) = app.store.space(space).await else {
                            continue;
                        };
                        names.insert(space, found.name.to_string());
                        found.name.to_string()
                    }
                };
                let path = instance_log(&app.layout, &instance.id);
                tail.follow(
                    path.clone(),
                    LineAttributes {
                        space: name,
                        version: instance.version.map(|v| v.to_string()),
                        instance: Some(instance.id.to_string()),
                        // Both streams of an instance go to one file.
                        stream: "stdout".to_owned(),
                    },
                    start,
                );
                followed.insert(instance.id, path);
            }
        }
        followed.retain(|id, path| {
            let keep = live.contains(id);
            if !keep {
                // Reads the last lines of an instance that has ended.
                tail.unfollow(path.clone());
            }
            keep
        });
        start = StartAt::Beginning;
        tokio::time::sleep(LOG_EXPORT_POLL).await;
    }
}

/// How often the users of instances of their own are looked at: twice
/// within `access.cache_ttl`, and never less often than this.
const ACCESS_WATCH_MAX: Duration = Duration::from_secs(15);

pub fn access_watch_interval(config: &HubConfig) -> Duration {
    (config.access.cache_ttl.as_std() / 2).clamp(Duration::from_millis(500), ACCESS_WATCH_MAX)
}

/// One look at every user that has an instance of their own
/// (`identity = "start"`): the instance of a user who was disabled, was
/// deleted or may no longer open the space is stopped, and its
/// connections close with it. While the database does not answer and
/// nothing young enough is cached, nothing is stopped. Returns how many
/// instances were stopped.
///
/// Each look asks the database and not the access cache, so a change
/// made by anything, another process included, is acted on at the first
/// look after it: within half of `access.cache_ttl`, and within 15
/// seconds at most. The answer is left in the cache, so the user's next
/// request is refused and does not start another instance. A change made
/// through this Hub's API empties the cache entries concerned at once.
pub async fn drop_users_without_access(app: &App) -> usize {
    let mut stopped = 0;
    for (space, user) in app.dispatcher.bound_users() {
        if app.auth.cache().user_may_open(user, space).await == Some(false) {
            let count = app.dispatcher.drop_user(space, user);
            if count > 0 {
                tracing::info!(%space, %user, "the user may no longer open the space; their instance was stopped");
            }
            stopped += count;
        }
    }
    stopped
}

async fn watch_per_user_access(app: Arc<App>) {
    let mut tick = tokio::time::interval(access_watch_interval(&app.config));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        drop_users_without_access(&app).await;
    }
}

/// Says at start what an operator must know: the standing warning of a
/// testing-only backend first, then each missing protection by name.
/// Keeps the warning about a configuration file at `path` that the Hub's
/// user can change, for the start log and `admin status`, and returns it.
pub fn note_config_file(app: &App, path: &Path) -> Option<String> {
    // The backends found missing `distinct_identity`, as the safeguards
    // read them.
    let identity_missing: Vec<String> = app
        .backends
        .names()
        .into_iter()
        .filter(|name| {
            app.protection_caps(name).is_some_and(|caps| {
                caps.report(openseat_exec::Protection::DistinctIdentity)
                    .is_some_and(|r| r.columns().iter().any(|c| c.is_missing_or_partial()))
            })
        })
        .map(str::to_owned)
        .collect();
    let warning = crate::check::writable_config_warning(&app.config, path, &identity_missing)?;
    let _ = app.config_file_warning.set(warning.clone());
    Some(warning)
}

fn announce(app: &App) {
    for warning in app.warnings() {
        tracing::warn!("{warning}");
    }
    // How this Hub joined is said only now: a start log begins with the
    // warnings above, the line of a backend for testing only first.
    if let Some(member) = app.holding.member() {
        member.announce();
    }
    for name in app.backends.names() {
        announce_missing(app, name);
    }
    // C50: what an unprotected backend means for this start.
    for name in app.unprotected_backends() {
        if app.config.safeguards.allow_unprotected {
            tracing::warn!(
                backend = %name,
                "content on backend `{name}` runs as the Hub's user, and `[safeguards] \
                 allow_unprotected` is set: every publisher gets every external token"
            );
        } else {
            tracing::warn!(
                backend = %name,
                "content on backend `{name}` runs as the Hub's user: no external token is given \
                 to content, no secret, integration or connection is stored, and no space is \
                 made public"
            );
        }
    }
}

/// Each required protection the backend `name` lacks, by name.
fn announce_missing(app: &App, name: &str) {
    let Some(named) = app.backends.get(name) else {
        return;
    };
    let caps = named.backend.capabilities();
    let required = crate::state::config_protections(&named.required);
    for missing in crate::state::missing_protections(&caps, &required, &openseat_exec::Work::ALL) {
        let reason = caps
            .protections
            .iter()
            .find(|r| r.protection.as_str() == missing.as_str())
            .map(|r| {
                if !r.instances.is_present() {
                    established_text(&r.instances)
                } else if !r.builds.is_present() {
                    format!("for builds: {}", established_text(&r.builds))
                } else {
                    format!("for runs: {}", established_text(&r.runs))
                }
            })
            .unwrap_or_default();
        tracing::error!(
            backend = %name,
            "the required protection `{missing}` is not present ({reason}). The Hub serves its API, \
             and refuses every deployment with `isolation.protection_missing` until it is \
             present. Run `openseat-hub check`."
        );
    }
}

/// The instances of `dispatcher` that are not over.
fn live_instances(dispatcher: &Dispatcher) -> Vec<(SpaceId, InstanceId)> {
    let mut live = Vec::new();
    for space in dispatcher.spaces() {
        let Some(status) = dispatcher.status(space) else {
            continue;
        };
        for instance in status.instances {
            if !instance.state.is_terminal() {
                live.push((space, instance.id));
            }
        }
    }
    live
}

/// Stops every instance of this node now, without draining, and waits up
/// to ten seconds for them to be over: what a node does that was declared
/// gone and may not rejoin (C92). Answers how many it stopped.
pub(crate) async fn stop_instances(dispatcher: &Dispatcher) -> usize {
    let live = live_instances(dispatcher);
    for (space, instance) in &live {
        let _ = dispatcher.stop_instance(*space, instance);
    }
    let started = std::time::Instant::now();
    while !live_instances(dispatcher).is_empty() && started.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    live.len()
}

/// Whether something of this node goes on after its Hub stopped: an
/// instance, or a run or a deployment that is not finished and names the
/// member (C111). When the database cannot say, the answer is yes: the
/// row then stays for the janitor or the next start to clean.
pub(crate) async fn runs_something(app: &App) -> bool {
    use openseat_store::repo::{DeploymentRepo, RunRepo};
    let Some(member) = app.holding.member() else {
        return false;
    };
    let me = member.id();
    // Also what this Hub cannot count: on a backend that does not answer, or
    // of a space whose spec it cannot read.
    if !live_instances(&app.dispatcher).is_empty() || app.dispatcher.runs_unseen() {
        return true;
    }
    let runs = app.store.list_unfinished_runs().await;
    let deployments = app.store.list_unfinished_deployments().await;
    match (runs, deployments) {
        (Ok(runs), Ok(deployments)) => {
            runs.iter().any(|run| run.node_id == me.as_str())
                || deployments.iter().any(|row| row.node_id == me.as_str())
        }
        _ => true,
    }
}

/// Ends the member at an orderly stop, as what goes on of this node says.
pub async fn leave(app: &App) {
    let running = runs_something(app).await;
    app.holding.leave(running).await;
}

/// Runs the server until it is asked to stop.
pub async fn serve(config_path: &Path) -> Result<(), String> {
    // The first process of a container reaps what is given to it.
    crate::reaper::start_if_first_process();
    let config = config::load(config_path)?;
    // Before telemetry is set up; `build` makes the same refusal.
    refuse_testing_backend(&config, privileges(), present)?;
    // Before anything makes an HTTP client: telemetry does.
    listener::install_crypto_provider();
    let telemetry = openseat_telemetry::init(&config::telemetry_config(&config))
        .map_err(|e| format!("telemetry cannot be set up: {e:?}"))?;
    let app = build(config, Some(telemetry.metrics().clone())).await?;
    let tls = listener::tls_config(&app.config, &app.certificates)?;
    note_config_file(&app, config_path);
    announce(&app);
    // A Hub that is refused as a member while it recovers stops the start
    // (C56, C92).
    let mut lost = app.holding.lost();
    tokio::select! {
        recovered = recover(&app) => recovered?,
        _ = lost.wait_for(|lost| *lost) => {
            // The runs taken up so far are let go of, not stopped: the
            // Hub that holds the database now takes them up (C136(2)).
            app.deployer.release_runs();
            return Err(app.holding.left_text());
        }
    }

    // A review that was used and never ended (this Hub stopped, or another
    // did) keeps no sealed value in its row (DB-28); a Hub that is making
    // one holds its changes in memory.
    if let Err(e) = openseat_store::repo::ReviewRepo::empty_running_reviews(&app.store).await {
        tracing::warn!("reviews that were left running were not emptied: {e}");
    }
    let address = app.config.server.listen;
    let tcp = tokio::net::TcpListener::bind(address).await.map_err(|e| {
        format!("cannot listen on {address}: {e}. Change `server.listen`, or free the port.")
    })?;
    let server = server(&app);
    let (stop, stopping) = watch::channel(false);
    start_shared_tasks(&app);
    let cleaner = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(HOUSEKEEPING);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut held = tokio::time::interval(HELD_PASS);
            held.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first pass a period after the start: the hourly clean-up
            // runs at once and does the same.
            let of_pods = of_pods(&app.config);
            let mut pods =
                tokio::time::interval_at(tokio::time::Instant::now() + PODS_PASS, PODS_PASS);
            pods.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = tick.tick() => housekeeping(&app).await,
                    _ = held.tick() => heal_held(&app).await,
                    _ = pods.tick() => pods_pass(&app, &of_pods).await,
                }
            }
        })
    };
    let access_watch = tokio::spawn(watch_per_user_access(Arc::clone(&app)));
    let role_watch = tokio::spawn(app.auth.watch_roles(openseat_auth::permissions::ROLE_POLL));
    // What a node does while it drains (piece 5.2e1).
    let draining = crate::drain::start(&app);
    let log_export = match telemetry.line_sink() {
        // Every look at an instance's log is a guarded call on the data
        // directory (stage 5, C128(4)): a directory that does not answer
        // does not hold the thread that follows the logs.
        Some(sink) => LogTail::start_guarded(
            LogTailConfig::default(),
            Some(sink),
            Arc::clone(telemetry.dropped()),
            Some(Arc::new(|look| {
                openseat_types::shared::files::call_blocking(move || {
                    look();
                    Ok(())
                })
                .is_ok()
            })),
        )
        .ok()
        .map(|tail| {
            let tail = Arc::new(tail);
            let task = tokio::spawn(export_instance_logs(Arc::clone(&app), Arc::clone(&tail)));
            (tail, task)
        }),
        None => None,
    };
    tracing::info!(
        "listening on {address} ({}), Hub at {}",
        if tls.is_some() { "TLS" } else { "plain HTTP" },
        app.hub_origin
    );
    let serving = tokio::spawn(listener::serve(
        server,
        tcp,
        tls,
        stopping,
        shutdown::REQUEST_LIMIT,
    ));

    let signal = tokio::select! {
        signal = shutdown::requested() => signal,
        _ = lost.wait_for(|lost| *lost) => {
            // C56, C92: this Hub was declared gone and may not rejoin:
            // another member is in its place. It leaves at once. Its runs
            // are let go of first, as at a stop (C136(2)): from now on it
            // stops and removes none.
            app.deployer.release_runs();
            let _ = stop.send(true);
            cleaner.abort();
            access_watch.abort();
            role_watch.abort();
            if let Some(task) = &draining {
                task.abort();
            }
            if let Some((_, task)) = log_export {
                task.abort();
            }
            return Err(app.holding.left_text());
        }
    };
    tracing::info!("{signal} received: finishing open requests; instances keep running");
    // The runs are let go of first, before anything else stops and long
    // before the store closes: from now on this Hub stops, records and
    // removes no run, whatever a start under way answers. The runs go on
    // under the service manager, and the next Hub takes them up (C136(2)).
    app.deployer.release_runs();
    let _ = stop.send(true);
    let _ = serving.await;
    cleaner.abort();
    access_watch.abort();
    role_watch.abort();
    if let Some(task) = &draining {
        task.abort();
    }
    if let Some((tail, task)) = log_export {
        task.abort();
        let _ = tokio::task::spawn_blocking(move || {
            tail.sync(shutdown::TELEMETRY_LIMIT);
            tail.shutdown();
        })
        .await;
    }
    // Dispatching ends; the instances stay for the next Hub to adopt.
    app.dispatcher.shutdown();
    // Nothing starts an instance any more: the mark of an orderly stop,
    // which the next start needs before it deletes a pod without a row
    // (stage 6, C35).
    crate::remote_sweep::at_stop(&app.store, &app.layout, &app.config).await;
    app.events.flush().await;
    let limit = shutdown::TELEMETRY_LIMIT;
    let _ = tokio::task::spawn_blocking(move || telemetry.shutdown(limit)).await;
    // An orderly stop ends the member's row (C111): as `stopped` when
    // nothing of this node runs, as `stopped_running` while instances or
    // runs go on. The next Hub on this host succeeds it at once.
    leave(&app).await;
    app.store.close().await;
    Ok(())
}

/// The sender of a Hub whose mail settings cannot be used: every mail
/// fails as a server that cannot be reached would, so that the outbox
/// keeps its rows and gives them up after a day.
struct Unusable(String);

impl openseat_types::ports::MailSender for Unusable {
    fn send<'a>(
        &'a self,
        _message: &'a openseat_types::mail::MailMessage,
    ) -> openseat_types::ports::PortFuture<'a, Result<String, openseat_types::mail::SendError>>
    {
        Box::pin(async move {
            Err(openseat_types::mail::SendError {
                for_good: false,
                server: true,
                message: format!("the mail settings cannot be used: {}", self.0),
            })
        })
    }
}

/// Gives the deployer the converters of the extensions that are on: a
/// foreign bundle of another format is `foreign.format_unknown`. The Hub
/// has the built-in `static` type, so Connect's finished HTML is converted
/// to it.
fn register_converters(config: &HubConfig, deployer: &Deployer<HubStore>) {
    #[cfg(feature = "connect")]
    if config.extensions.connect.enabled {
        deployer.add_converter(Arc::new(
            openseat_ext_connect::convert::ConnectConverter::new().with_static_type(true),
        ));
    }
    #[cfg(not(feature = "connect"))]
    let _ = (config, deployer);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the first cluster showed: `init-admin` established the
    /// `kubernetes` backend as a start does (six probe pods, a pod for
    /// each image, minutes). A command leaves such a backend apart, and a
    /// Hub leaves none.
    #[test]
    fn a_command_leaves_apart_the_backends_whose_instances_are_pods() {
        let text = format!(
            "[[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
             namespace = \"content\"\nvolume_claim = \"data\"\n\
             agent_image = \"registry.example.com/openseat/agent@sha256:{}\"\n\
             architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"4GiB\"\n\
             [[backends]]\nname = \"here\"\nkind = \"process\"\n",
            "0".repeat(64)
        );
        let config: HubConfig = toml::from_str(&text).unwrap();
        let apart = left_apart(&config, Opening::Command);
        assert_eq!(apart, HashSet::from(["k8s".to_owned()]));
        assert!(left_apart(&config, Opening::Hub).is_empty());
        // The same backends are the ones whose own clean-up the Hub runs
        // every minute: the admission rules are due every five minutes,
        // which an hourly clean-up alone would not keep.
        assert_eq!(of_pods(&config), HashSet::from(["k8s".to_owned()]));
        // And the ones of which every protection is probed again while it
        // is pending: such a backend starts nothing meanwhile.
        let required = [Protection::FsIsolation];
        assert!(watched(&required, true).contains(&Protection::ResourceLimits));
        assert_eq!(watched(&required, true).len(), Protection::ALL.len());
        assert_eq!(
            watched(&required, false),
            [Protection::FsIsolation, Protection::DistinctIdentity]
        );
        let limits_pending = answer(Protection::ResourceLimits, ProbeOutcome::NotAttempted);
        assert!(probe_again(&Ok(limits_pending.clone()), &watched(&required, true)).is_some());
        assert!(probe_again(&Ok(limits_pending), &watched(&required, false)).is_none());
        const {
            assert!(
                PODS_PASS.as_secs() * 5
                    <= openseat_exec::kubernetes::protect::ADMISSION_EVERY.as_secs()
            );
        }
    }
    use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope};
    use std::sync::Mutex;
    use std::time::Instant;

    /// Review of 6.1-H: `establish_at_start` itself, with what
    /// `left_apart`, `of_pods` and `watched` give it. As a command it
    /// probes no backend whose instances are pods, and the others as
    /// usual. As a Hub it probes every backend, and probes one of pods
    /// again while any protection is pending, required or not; another
    /// backend is probed again only for those it watches.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn establish_at_start_leaves_apart_and_watches_as_the_opening_says() {
        use openseat_exec::fake::{Call, FakeBackend};
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "[[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
             namespace = \"content\"\nvolume_claim = \"data\"\n\
             agent_image = \"registry.example.com/openseat/agent@sha256:{}\"\n\
             architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"4GiB\"\n\
             [[backends]]\nname = \"here\"\nkind = \"process\"\n",
            "0".repeat(64)
        );
        let config: HubConfig = toml::from_str(&text).unwrap();
        let store: HubStore =
            openseat_store::sqlite::SqliteStore::open(&dir.path().join("hub.db"), 0)
                .await
                .unwrap()
                .into();
        let delays = ProbeDelays {
            unreachable: Duration::from_millis(50),
            undecided: Duration::from_millis(50),
            undecided_max: Duration::from_millis(50),
        };
        // Each backend leaves `resource_limits` unprobed, which nobody
        // requires.
        let opened = |opening: Opening| {
            let pods = Arc::new(FakeBackend::with_capabilities(answer(
                Protection::ResourceLimits,
                ProbeOutcome::NotAttempted,
            )));
            let here = Arc::new(FakeBackend::with_capabilities(answer(
                Protection::ResourceLimits,
                ProbeOutcome::NotAttempted,
            )));
            let backends = Arc::new(
                Backends::new(
                    vec![
                        Named {
                            name: "k8s".to_owned(),
                            required: Vec::new(),
                            backend: pods.clone(),
                        },
                        Named {
                            name: "here".to_owned(),
                            required: Vec::new(),
                            backend: here.clone(),
                        },
                    ],
                    "k8s",
                    Arc::new(openseat_exec::set::MemoryRecords::default()),
                )
                .unwrap(),
            );
            let observer = Arc::new(crate::safeguards::Observer::new(
                store.clone(),
                Arc::new(openseat_store::sqlite::EventWriter::start(store.clone())),
                None,
                HashMap::new(),
                &config,
            ));
            let apart = left_apart(&config, opening);
            let of_pods = of_pods(&config);
            async move {
                establish_at_start(&backends, &observer, &apart, &of_pods, delays).await;
                (pods, here)
            }
        };
        let establishments = |fake: &FakeBackend| {
            fake.calls()
                .iter()
                .filter(|c| matches!(c, Call::Establish))
                .count()
        };

        let (pods, here) = opened(Opening::Command).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            establishments(&pods),
            0,
            "a command probes no backend of pods"
        );
        assert_eq!(establishments(&here), 1, "and the others once");

        let (pods, here) = opened(Opening::Hub).await;
        let began = Instant::now();
        while establishments(&pods) < 3 && began.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            establishments(&pods) >= 3,
            "a backend of pods is probed again while any protection is pending"
        );
        assert_eq!(
            establishments(&here),
            1,
            "another only for those it watches"
        );
    }

    /// What a probing kind declares after a probe whose answer about one
    /// protection is one check for instances with `outcome`, and one for
    /// builds that was refused.
    fn answer(protection: Protection, outcome: ProbeOutcome) -> Capabilities {
        let check = |name: &str, scope, outcome| ProbeCheck {
            name: name.to_owned(),
            protection,
            scope,
            outcome,
            detail: String::new(),
        };
        let checks = vec![
            check("for-instances", ProbeScope::Instances, outcome),
            check("for-builds", ProbeScope::Builds, ProbeOutcome::Refused),
        ];
        let mut caps = Capabilities::uniform("probing", &openseat_exec::Established::Tested);
        caps.protections = openseat_exec::systemd::protections_from(&checks);
        caps
    }

    #[test]
    fn only_a_probe_that_left_a_required_protection_undecided_is_tried_again() {
        let limits = Protection::ResourceLimits;
        let required = [limits, Protection::FsIsolation];
        // Not made: nothing is known, so the probe is tried again.
        assert_eq!(
            probe_again(&Ok(answer(limits, ProbeOutcome::NotAttempted)), &required),
            Some(ProbeAgain::Undecided(vec!["resource_limits".to_owned()]))
        );
        // Made and allowed, or made and not judged: the protection is
        // missing, and another probe would say the same. The Hub refuses
        // deployments and waits for the operator.
        for decided in [ProbeOutcome::Allowed, ProbeOutcome::Unknown] {
            assert_eq!(probe_again(&Ok(answer(limits, decided)), &required), None);
        }
        // Made and refused: established.
        assert_eq!(
            probe_again(&Ok(answer(limits, ProbeOutcome::Refused)), &required),
            None
        );
        // Not made, but the operator does not require it.
        assert_eq!(
            probe_again(
                &Ok(answer(
                    Protection::NetworkPolicy,
                    ProbeOutcome::NotAttempted
                )),
                &required
            ),
            None
        );
        // A helper that cannot be asked.
        assert_eq!(
            probe_again(&Err("no helper".to_owned()), &required),
            Some(ProbeAgain::Unreachable("no helper".to_owned()))
        );
    }

    #[tokio::test]
    async fn the_probe_is_tried_again_on_a_timer_until_nothing_required_is_undecided() {
        let limits = Protection::ResourceLimits;
        let not_made = || Ok(answer(limits, ProbeOutcome::NotAttempted));
        // What the probes after the first answer, in order.
        let answers = Mutex::new(vec![
            not_made(),
            not_made(),
            not_made(),
            Err("the helper went away".to_owned()),
            Ok(answer(limits, ProbeOutcome::Refused)),
        ]);
        let times = Mutex::new(Vec::new());
        let delays = ProbeDelays {
            unreachable: Duration::from_millis(15),
            undecided: Duration::from_millis(40),
            undecided_max: Duration::from_millis(160),
        };
        let begun = Instant::now();
        probe_until_decided(
            || {
                times.lock().unwrap().push(begun.elapsed());
                let next = answers.lock().unwrap().remove(0);
                async move { next }
            },
            vec![limits],
            delays,
            ProbeAgain::Undecided(vec!["resource_limits".to_owned()]),
        )
        .await;
        // It stopped at the probe that decided, and asked no more.
        assert!(answers.lock().unwrap().is_empty());
        let times = times.into_inner().unwrap();
        assert_eq!(times.len(), 5);
        // Never at once, and less often each time, up to the longest wait:
        // 40, 80, 160 and 160 milliseconds, then 15 for the helper.
        let ms = |d: Duration| d.as_millis();
        assert!(ms(times[0]) >= 40, "{times:?}");
        assert!(ms(times[1] - times[0]) >= 80, "{times:?}");
        assert!(ms(times[2] - times[1]) >= 160, "{times:?}");
        assert!(ms(times[3] - times[2]) >= 160, "{times:?}");
        assert!(
            ms(times[3] - times[2]) < 320,
            "the wait has a longest: {times:?}"
        );
        assert!(ms(times[4] - times[3]) >= 15, "{times:?}");
    }

    /// [C148(2), C149(7)] A backend whose kind refuses its runtime has it
    /// try the refusal again while it stands, at once and then less often
    /// up to the longest wait, whatever a try answers, and not while it
    /// does not refuse. On the test clock: the times are exact. Mutations
    /// caught: no try after the start (the refusal stayed until a
    /// restart); the tries stopped at the first that answered without an
    /// error though the refusal stood.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_of_the_runtime_is_tried_again_until_it_ends() {
        let refusal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let times = Arc::new(Mutex::new(Vec::new()));
        let delays = ProbeDelays {
            unreachable: Duration::from_secs(30),
            undecided: Duration::from_secs(10),
            undecided_max: Duration::from_secs(40),
        };
        let begun = tokio::time::Instant::now();
        let watching = {
            let (seen, cleared, times) = (
                Arc::clone(&refusal),
                Arc::clone(&refusal),
                Arc::clone(&times),
            );
            tokio::spawn(retry_while_refused(
                "podman".to_owned(),
                move || seen.lock().unwrap().clone(),
                move || {
                    let mut times = times.lock().unwrap();
                    times.push(begun.elapsed().as_secs());
                    // The first three tries leave the refusal, as a kind
                    // with nothing running does; at the fourth, a start
                    // was seen.
                    if times.len() == 4 {
                        *cleared.lock().unwrap() = None;
                    }
                    async { Ok(()) }
                },
                delays,
            ))
        };
        // Not refused: looked at after 30 and 60 seconds, never tried.
        tokio::time::sleep(Duration::from_secs(80)).await;
        assert!(times.lock().unwrap().is_empty());
        *refusal.lock().unwrap() = Some("no source of liveness".to_owned());
        // Long after the fourth try: nothing more is asked.
        tokio::time::sleep(Duration::from_secs(1000)).await;
        watching.abort();
        // At the next look, at 90 seconds; then after 10, 20 and 40.
        assert_eq!(*times.lock().unwrap(), [90, 100, 120, 160]);
    }

    #[tokio::test]
    async fn a_protection_seen_missing_is_not_probed_again() {
        // The decision whether to start the timer at all: a probe whose
        // forbidden action succeeded settles it, at the first answer.
        let limits = Protection::ResourceLimits;
        let calls = Mutex::new(0);
        let delays = ProbeDelays {
            unreachable: Duration::from_millis(1),
            undecided: Duration::from_millis(1),
            undecided_max: Duration::from_millis(1),
        };
        probe_until_decided(
            || {
                *calls.lock().unwrap() += 1;
                async move { Ok(answer(limits, ProbeOutcome::Allowed)) }
            },
            vec![limits],
            delays,
            ProbeAgain::Undecided(vec!["resource_limits".to_owned()]),
        )
        .await;
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[test]
    fn a_new_data_directory_gets_the_layout_version_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        ensure_layout(&layout).unwrap();
        assert_eq!(
            std::fs::read_to_string(layout.layout_version_file()).unwrap(),
            "1\n"
        );
        ensure_layout(&layout).unwrap();
    }

    #[test]
    fn the_database_and_the_layout_version_are_created_for_the_hubs_user_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        ensure_layout(&layout).unwrap();
        for file in [layout.database(), layout.layout_version_file()] {
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
        // A database that exists is not emptied by a second start.
        std::fs::write(layout.database(), b"kept").unwrap();
        ensure_layout(&layout).unwrap();
        assert_eq!(std::fs::read(layout.database()).unwrap(), b"kept");
    }

    #[test]
    fn a_data_directory_of_a_newer_release_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path(), dir.path().join("run"));
        std::fs::write(layout.layout_version_file(), "2\n").unwrap();
        let err = ensure_layout(&layout).unwrap_err();
        assert!(err.contains("newer release"), "{err}");
        std::fs::write(layout.layout_version_file(), "soon\n").unwrap();
        assert!(ensure_layout(&layout).is_err());
    }
}
