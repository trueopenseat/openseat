//! Starting the Hub, in a fixed order: configuration, layout version,
//! migrations, keys, content types, backend and capability check,
//! clean-up of what a stopped Hub left, adoption, listeners.

use crate::listener::{self, Server};
use crate::state::{
    App, BackendConnector, BackendHandle, ServableDomains, StoreResolver, established_text, now_ms,
    warnings,
};
use crate::{api, config, shutdown};
use openseat_auth::Auth;
use openseat_deploy::{Deployer, Parts};
use openseat_dispatch::{Clock, DispatchOptions, Dispatcher, SystemClock, WantedSpec};
use openseat_exec::DynBackend;
use openseat_exec::logs::instance_log;
use openseat_exec::process::ProcessBackend;
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_proxy::{ProxyConfig, ProxyService};
use openseat_secrets::Keys;
use openseat_store::repo::SpaceRepo;
use openseat_store::sqlite::{EventWriter, SqliteStore};
use openseat_telemetry::{LineAttributes, LogTail, LogTailConfig, Metrics, StartAt};
use openseat_types::config::{BackendKind, HubConfig, Protection};
use openseat_types::event::EventSink;
use openseat_types::helper_protocol::{HELPER_SOCKET, ProbeCheck};
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::paths::{LAYOUT_VERSION, Layout};
use openseat_types::ports::Signer;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// How often the clean-up runs.
const HOUSEKEEPING: Duration = Duration::from_secs(60 * 60);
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
            private_file(&layout.database(), b"")?;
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
///
/// Nothing lifts these refusals. A `process` entry beside another backend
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
    Ok(())
}

/// Has the systemd backend test, through the helper's probe units, which
/// protections this host really provides. Until that has succeeded the
/// backend declares every protection missing. Returns the single attempts,
/// or why the host could not be probed. A `process` backend has nothing
/// to establish.
pub async fn establish(handle: &BackendHandle) -> Option<Result<Vec<ProbeCheck>, String>> {
    match handle {
        BackendHandle::Systemd(backend) => Some(backend.establish().await.map_err(|e| e.message)),
        BackendHandle::Process(_) => None,
    }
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

/// Whether a probe's result calls for another probe. It does not when
/// every required protection is decided: established, or seen missing
/// because a forbidden action succeeded or could not be judged. Another
/// probe would only say the same.
fn probe_again(
    result: &Result<Vec<ProbeCheck>, String>,
    required: &[Protection],
) -> Option<ProbeAgain> {
    match result {
        Err(why) => Some(ProbeAgain::Unreachable(why.clone())),
        Ok(checks) => {
            let undecided: Vec<String> = openseat_exec::systemd::undecided(checks)
                .into_iter()
                .map(|p| p.as_str().to_owned())
                .filter(|name| required.iter().any(|r| r.as_str() == name))
                .collect();
            (!undecided.is_empty()).then_some(ProbeAgain::Undecided(undecided))
        }
    }
}

/// Probes again, on a timer, until a probe has decided every required
/// protection. `again` is why the probe before did not.
async fn probe_until_decided<F, Fut>(
    mut probe: F,
    required: Vec<Protection>,
    delays: ProbeDelays,
    mut again: ProbeAgain,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Vec<ProbeCheck>, String>>,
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
                    "the host was probed again and every required protection is decided; \
                     `openseat-hub check` shows each"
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

/// Probes the host as the Hub starts. A helper that is not running yet
/// does not keep the Hub from serving its API: deployments are refused
/// meanwhile, and the probe is tried again until it has run.
///
/// The same holds for a probe that did not get to every attempt, as
/// happens on a busy machine. An attempt that was not made is not a
/// protection, so deployments that require it are refused; but it is no
/// sign of a missing protection either, so the Hub does not stay that way
/// until it is restarted: the probe is tried again.
async fn establish_at_start(handle: &BackendHandle, required: Vec<Protection>) {
    let BackendHandle::Systemd(backend) = handle else {
        return;
    };
    let result = backend.establish().await.map_err(|e| e.message);
    let Some(again) = probe_again(&result, &required) else {
        return;
    };
    match &again {
        ProbeAgain::Unreachable(why) => tracing::error!(
            "the host's protections could not be established: {why}. Every deployment is \
             refused until they are; trying again every {} seconds.",
            PROBE_DELAYS.unreachable.as_secs()
        ),
        ProbeAgain::Undecided(names) => tracing::error!(
            "the probe did not get to every attempt, so these required protections are \
             undecided: {}. Nothing was seen to be allowed. Deployments are refused until a \
             probe has decided them; trying again in {} seconds, then less often.",
            names.join(", "),
            PROBE_DELAYS.undecided.as_secs()
        ),
    }
    let backend = Arc::clone(backend);
    tokio::spawn(probe_until_decided(
        move || {
            let backend = Arc::clone(&backend);
            async move { backend.establish().await.map_err(|e| e.message) }
        },
        required,
        PROBE_DELAYS,
        again,
    ));
}

/// The backend the configuration names. Refuses the `test` kind of test
/// builds: a test gives its backend itself.
pub fn backend(config: &HubConfig, layout: &Layout) -> Result<BackendHandle, String> {
    let builds = config::build_settings(config);
    Ok(match config.default_backend().kind {
        BackendKind::Process => BackendHandle::Process(
            ProcessBackend::new(layout.clone(), builds).with_output_limits(
                openseat_exec::runs::OutputLimits {
                    size: config.limits.output_size.as_bytes(),
                    files: u64::from(config.limits.output_files),
                },
            ),
        ),
        BackendKind::Systemd => BackendHandle::Systemd(Arc::new(SystemdBackend::new(
            layout.clone(),
            HelperClient::new(HELPER_SOCKET),
            builds,
        ))),
        // Only a test build has another kind: `test`, whose backend the
        // test gives.
        #[allow(unreachable_patterns)]
        _ => {
            return Err(format!(
                "backend `{}`: a `test` backend is given by the test, and is not built from the configuration",
                config.default_backend().name
            ));
        }
    })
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
    refuse_testing_backend(&config, privileges(), present)?;
    if let Some(problem) = config::extension_problem(&config) {
        return Err(problem);
    }
    let layout = config::layout(&config);
    ensure_layout(&layout)?;
    let store = SqliteStore::open(&layout.database(), now_ms())
        .await
        .map_err(|e| format!("{e}. If a Hub is running on this data directory, stop it first."))?;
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
    let backend_handle = backend(&config, &layout)?;
    let required = config.required_protections(config.default_backend());
    establish_at_start(&backend_handle, required).await;
    // Every unit gets its Hub socket through this wrapper.
    let hub_sockets = Arc::new(crate::hub_socket::HubSockets::with_limits(
        crate::hub_socket::SocketLimits {
            total: usize::try_from(config.limits.hub_socket_connections).unwrap_or(usize::MAX),
            ..crate::hub_socket::SocketLimits::default()
        },
    ));
    let socket_backend = Arc::new(crate::hub_socket::SocketBackend::new(
        backend_handle.dynamic(),
        Arc::clone(&hub_sockets),
    ));
    let backend: Arc<dyn DynBackend> = socket_backend.clone();
    let events = EventWriter::start(store.clone());
    let sink: Arc<dyn EventSink> = Arc::new(events.clone());
    let signer: Arc<dyn Signer> = Arc::new(keys.signer());
    let dispatcher = Dispatcher::new(
        Arc::clone(&backend),
        clock.clone(),
        Arc::clone(&sink),
        Arc::clone(&signer),
        metrics.clone(),
        DispatchOptions::from_config(&config.dispatch, &config.limits),
    );
    let auth = Auth::new(
        store.clone(),
        Arc::clone(&signer),
        keys.sealer(),
        Arc::clone(&sink),
        auth_clock,
        config::auth_config(&config),
    )
    .map_err(|e| format!("sign-in cannot be set up: {}", e.message))?;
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
    let deploy_config = config::deploy_config(&config);
    let deployer = Deployer::new(Parts {
        store: Arc::new(store.clone()),
        backend: Arc::clone(&backend),
        environments: backend_handle.environments(),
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
    let upload_limits = crate::api::uploads::UploadLimits::of(&config.limits);
    let app = Arc::new(App {
        bundle_uploads: Arc::new(crate::api::uploads::Uploads::new("bundles", upload_limits)),
        held_uploads: Arc::new(crate::api::uploads::Uploads::new("archives", upload_limits)),
        mail,
        hub_sockets,
        socket_backend,
        integrations,
        hub_origin: config::hub_origin(&config),
        certificates,
        backend_config: config.default_backend().clone(),
        config,
        layout,
        store,
        events,
        auth,
        deployer,
        dispatcher,
        backend,
        backend_handle,
        registry,
        resolver,
        metrics,
        signer,
        open_addresses: Arc::default(),
        follows: Arc::default(),
        detects: Arc::default(),
        checker,
    });
    app.hub_sockets.attach(&app);
    crate::follow::set_up(&app);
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

/// What answers requests: the API and pages of the Hub host, and the
/// proxy for the hosts of spaces.
pub fn server(app: &Arc<App>) -> Arc<Server> {
    let proxy = ProxyService::new(
        Arc::new(app.dispatcher.clone()),
        Arc::new(BackendConnector(Arc::clone(&app.backend))),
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
    Arc::new(Server {
        router: api::router(Arc::clone(app)),
        proxy,
        app: Arc::clone(app),
    })
}

/// Puts right what a Hub that stopped half-way left, and takes the
/// instances that kept running back into service.
pub async fn recover(app: &App) -> Result<(), String> {
    let report = app
        .deployer
        .recover()
        .await
        .map_err(|e| format!("cleaning up after the last run failed: {}", e.message))?;
    if !report.deployments.is_empty() || report.changes > 0 || report.environments > 0 {
        tracing::warn!(
            deployments = report.deployments.len(),
            changes = report.changes,
            environments = report.environments,
            temp_dirs = report.temp_dirs,
            "the Hub stopped while work was in progress; it is marked `deploy.interrupted`"
        );
    }
    // The Hub sockets of runs that went on while no Hub looked are bound
    // again in the directories the runs see.
    bind_running_runs(app).await;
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
    app.deployer.start_runner();
    app.deployer.start_scheduler();
    app.deployer.start_outbox();
    app.deployer.start_follower();
    let specs = app
        .deployer
        .wanted_specs()
        .await
        .map_err(|e| format!("reading what the spaces should run failed: {}", e.message))?;
    for space in &specs.platform_changed {
        tracing::warn!(%space, "the space's environment was built for another platform; deploy it again");
    }
    // A backend that cannot be reached now (the helper is not running)
    // does not keep the Hub from serving its API: adoption is tried
    // again until it succeeds, and deployments fail meanwhile.
    if let Err(e) = adopt(app, specs.wanted.clone()).await {
        tracing::error!(
            "the running instances could not be adopted: {}. Spaces do not serve until the \
             backend answers; trying again every {} seconds.",
            e.message,
            ADOPT_RETRY.as_secs()
        );
        let dispatcher = app.dispatcher.clone();
        let wanted = specs.wanted;
        let sockets = Arc::clone(&app.socket_backend);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(ADOPT_RETRY).await;
                match dispatcher.adopt(wanted.clone()).await {
                    Ok(adopted) => {
                        tracing::info!(spaces = adopted.spaces, "instances adopted");
                        sweep_hub_sockets(&sockets).await;
                        return;
                    }
                    Err(e) => tracing::warn!("adoption failed again: {}", e.message),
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

/// Binds the Hub socket of every run the store says is running.
async fn bind_running_runs(app: &App) {
    let runs = match openseat_store::repo::RunRepo::list_unfinished_runs(&app.store).await {
        Ok(runs) => runs,
        Err(e) => {
            tracing::warn!("the runs whose Hub sockets to bind cannot be read: {e}");
            return;
        }
    };
    for run in runs {
        if run.state == openseat_types::api::runs::RunState::Running
            && let Some(instance) = &run.instance_id
        {
            app.socket_backend
                .adopt(run.space_id, instance, run.version_id)
                .await;
        }
    }
}

/// Removes the Hub socket directories no unit uses, once every unit that
/// runs was adopted.
async fn sweep_hub_sockets(sockets: &crate::hub_socket::SocketBackend) {
    let removed = sockets.sweep().await;
    if removed > 0 {
        tracing::info!(
            removed,
            "Hub socket directories of units that ended were removed"
        );
    }
}

async fn adopt(app: &App, wanted: Vec<(SpaceId, WantedSpec)>) -> openseat_types::Result<()> {
    let adopted = app.dispatcher.adopt(wanted).await?;
    sweep_hub_sockets(&app.socket_backend).await;
    tracing::info!(
        spaces = adopted.spaces,
        ready = adopted.ready.len(),
        starting = adopted.starting.len(),
        draining = adopted.draining.len(),
        stopped = adopted.stopped.len(),
        "instances adopted"
    );
    Ok(())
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

pub async fn housekeeping(app: &App) {
    let report = app.deployer.run_once(now_ms()).await;
    tracing::info!(?report, "clean-up done");
    sweep_runs(app).await;
    if let Err(e) = app.auth.sweep().await {
        tracing::warn!("removing expired sessions failed: {}", e.message);
    }
    app.integrations.sweep(now_ms()).await;
    // The `process` kind rotates its instances' logs.
    if let BackendHandle::Process(process) = &app.backend_handle
        && let Err(e) = DynBackend::housekeeping(process).await
    {
        tracing::warn!("rotating instance logs failed: {}", e.message);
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
fn announce(app: &App) {
    for warning in warnings(&app.config, &app.backend.capabilities()) {
        tracing::warn!("{warning}");
    }
    let caps = app.backend.capabilities();
    for missing in app.missing_protections() {
        let reason = caps
            .protections
            .iter()
            .find(|r| r.protection.as_str() == missing.as_str())
            .map(|r| {
                if r.instances.is_present() {
                    format!("for builds: {}", established_text(&r.builds))
                } else {
                    established_text(&r.instances)
                }
            })
            .unwrap_or_default();
        tracing::error!(
            "the required protection `{missing}` is not present ({reason}). The Hub serves its API, \
             and refuses every deployment with `isolation.protection_missing` until it is \
             present. Run `openseat-hub check`."
        );
    }
}

/// Runs the server until it is asked to stop.
pub async fn serve(config_path: &Path) -> Result<(), String> {
    let config = config::load(config_path)?;
    // Before telemetry is set up; `build` makes the same refusal.
    refuse_testing_backend(&config, privileges(), present)?;
    // Before anything makes an HTTP client: telemetry does.
    listener::install_crypto_provider();
    let telemetry = openseat_telemetry::init(&config::telemetry_config(&config))
        .map_err(|e| format!("telemetry cannot be set up: {e:?}"))?;
    let app = build(config, Some(telemetry.metrics().clone())).await?;
    let tls = listener::tls_config(&app.config, &app.certificates)?;
    announce(&app);
    recover(&app).await?;

    let address = app.config.server.listen;
    let tcp = tokio::net::TcpListener::bind(address).await.map_err(|e| {
        format!("cannot listen on {address}: {e}. Change `server.listen`, or free the port.")
    })?;
    let server = server(&app);
    let (stop, stopping) = watch::channel(false);
    let cleaner = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(HOUSEKEEPING);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                housekeeping(&app).await;
            }
        })
    };
    let access_watch = tokio::spawn(watch_per_user_access(Arc::clone(&app)));
    let log_export = match telemetry.line_sink() {
        Some(sink) => LogTail::start(
            LogTailConfig::default(),
            Some(sink),
            Arc::clone(telemetry.dropped()),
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

    let signal = shutdown::requested().await;
    tracing::info!("{signal} received: finishing open requests; instances keep running");
    let _ = stop.send(true);
    let _ = serving.await;
    cleaner.abort();
    access_watch.abort();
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
    app.events.flush().await;
    let limit = shutdown::TELEMETRY_LIMIT;
    let _ = tokio::task::spawn_blocking(move || telemetry.shutdown(limit)).await;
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
fn register_converters(config: &HubConfig, deployer: &Deployer<SqliteStore>) {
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
    use openseat_types::helper_protocol::{ProbeOutcome, ProbeScope};
    use std::sync::Mutex;
    use std::time::Instant;

    /// A probe's answer about one protection: one check for instances
    /// with `outcome`, and one for builds that was refused.
    fn answer(protection: Protection, outcome: ProbeOutcome) -> Vec<ProbeCheck> {
        let check = |name: &str, scope, outcome| ProbeCheck {
            name: name.to_owned(),
            protection,
            scope,
            outcome,
            detail: String::new(),
        };
        vec![
            check("for-instances", ProbeScope::Instances, outcome),
            check("for-builds", ProbeScope::Builds, ProbeOutcome::Refused),
        ]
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
