//! The kinds' factory: the one place that turns a `[[backends]]` entry
//! into a backend. Nothing else names a kind's type or matches on its
//! `BackendKind`.

use crate::backend::{Capabilities, Capacity, FileWork, ListenMode, Location, Protection, Storage};
use crate::env::{BuildSettings, BuildSlots};
use crate::process::ProcessBackend;
use crate::process::ProcessOptions;
use crate::runs::OutputLimits;
use crate::set::{KindBackend, Records};
use crate::systemd::SystemdBackend;
use crate::systemd::helper_client::HelperClient;
use crate::systemd::volumes::VolumeSettings;
use openseat_types::config::{BackendConfig, BackendKind, HubConfig};
use openseat_types::paths::{Layout, Prefix};
use std::collections::BTreeMap;
use std::sync::Arc;

/// What the Hub gives a kind whose instances run elsewhere (stage 6): the
/// rows of its pods, the proof that another holder is gone, the authority
/// its certificates are signed with, and who this Hub is.
#[derive(Clone)]
pub struct RemoteParts {
    pub records: Arc<dyn crate::remote::records::RemoteRecords>,
    pub holders: Arc<dyn crate::remote::records::Holders>,
    pub authorities: crate::remote::authority::Authorities,
    pub installation: String,
    /// This member's id, and its lasting name (C32).
    pub member_id: String,
    pub owner_name: String,
    /// By backend: what the database and the operator say of the sweep of
    /// pods without a row at this start (C35). A backend that is not
    /// named starts with the sweep shut.
    pub sweeps: BTreeMap<String, crate::remote::machine::SweepStart>,
    /// Where each backend that is made puts the gate of its sweep, for
    /// whoever shows it (`admin status`).
    pub gates: crate::remote::machine::SweepGates,
    /// How the cluster's API is reached. `None`: as a pod of the cluster
    /// reaches it, with its service account.
    pub api: Option<crate::kubernetes::ApiConfig>,
    /// Where the Hub puts what counts a backend's capacity, once it has
    /// it: a build's pod and a maintenance pod are counted there with
    /// the instances and runs (C37).
    pub rooms: crate::kubernetes::tasks::PodRooms,
    /// Where the Hub puts the server of its Hub sockets, once it has one:
    /// a unit's connections to the Hub socket, which its agent carries,
    /// are served there with the instance their connection was made for
    /// (C22, piece 6.2-B). Until then, and in a program that serves no
    /// Hub socket, they are refused.
    pub hub_sockets: crate::remote::hub_socket::HubSocketEntry,
    /// What examines a backend in the place of the cluster's own facts
    /// and probe pods. `None`: the cluster itself, as in every Hub. A
    /// test of `check` gives a stand-in, as with `api`.
    pub examine: Option<Examine>,
    /// The gate of the Hub's `hub.lock` (stage 6, C89): the cluster's API
    /// asks it before every request that changes something, and the
    /// machine before `env` and `stop`. `None` in a program that holds
    /// no lock (`check`, the commands).
    pub fence: Option<openseat_types::fence::Fence>,
    /// Whether the machine stands down on `agent.epoch_lower` for a row
    /// it holds (C96 (2)): where the Hub's `hub.lock` is exclusive.
    pub stand_down: bool,
    /// Whether this Hub is the first of its copy of the state (6.4-J,
    /// C96 (3)): only such a Hub raises the epoch floor.
    pub alone: bool,
}

/// A stand-in for what examines a backend of pods: the facts beside the
/// pods, and the probe pods.
#[derive(Clone)]
pub struct Examine {
    pub facts: Arc<dyn crate::kubernetes::protect::Facts>,
    pub probes: Arc<dyn crate::kubernetes::probes::PodProbes>,
}

/// The entries of the configuration: `[[backends]]`, or without it the one
/// `systemd` backend named `default`.
pub fn entries(config: &HubConfig) -> Vec<&BackendConfig> {
    if config.backends.is_empty() {
        vec![config.default_backend()]
    } else {
        config.backends.iter().collect()
    }
}

/// Whether a backend of the configuration keeps notes of what it did in
/// files of the data directory (a `podman` backend does; the others keep
/// theirs in the database, or none). What `admin status` reads of the volume
/// for them is read only then.
pub fn keeps_notes_in_files(config: &HubConfig) -> bool {
    entries(config)
        .into_iter()
        .any(|entry| entry.kind == BackendKind::Podman)
}

/// Where the Hub keeps its files. The helper serves the host's runtime
/// directory, `/run/P` of the configuration's prefix (C156(5)), so a Hub
/// with a `systemd` backend uses it; any other keeps its runtime files
/// inside the data directory, so that an unprivileged Hub needs no
/// `/run/openseat`.
pub fn layout(config: &HubConfig) -> Layout {
    let data = &config.server.data_dir;
    let helper = entries(config)
        .iter()
        .any(|entry| served_by_helper(entry.kind));
    let prefix = config.isolation.prefix();
    let layout = if helper {
        Layout::for_prefix(data, &prefix)
    } else {
        Layout::new(data, data.join("run")).with_prefix(prefix)
    };
    let layout = match &config.storage.volumes_dir {
        Some(dir) => layout.with_volumes_dir(dir),
        None => layout,
    };
    let layout = match &config.server.state_dir {
        Some(dir) => layout.with_state_dir(dir),
        None => layout,
    };
    // The member's lock is where `node.runtime_dir` says (C116(3)); the
    // sockets and every other runtime file stay in the runtime directory.
    match &config.node.runtime_dir {
        Some(dir) => layout.with_lock_dir(dir),
        None => layout,
    }
}

/// The socket of the helper of `prefix`, where one of `kinds` works with
/// it. The Hub asks the helper there for the trial as root on the data
/// directory (stage 5, C68). The path is the prefix's own, derived
/// (C156(2)).
pub fn helper_socket(
    kinds: impl IntoIterator<Item = BackendKind>,
    prefix: &Prefix,
) -> Option<std::path::PathBuf> {
    kinds
        .into_iter()
        .any(served_by_helper)
        .then(|| prefix.helper_socket())
}

/// Whether every one of `kinds` makes the sockets of the runtime
/// directory only inside its pods, and there is one: the kind
/// `kubernetes` puts an application's socket in its pod's shared
/// directory on the volume, made and used by the processes of that one
/// pod, and the Hub itself makes none there (its Hub sockets are relayed
/// by the agents). Such a socket is of one machine even on a network
/// file system, so the check of the data directory `sockets` does not
/// apply (cluster run of 6.3-A).
pub fn sockets_only_in_pods(kinds: impl IntoIterator<Item = BackendKind>) -> bool {
    let mut any = false;
    for kind in kinds {
        if !makes_sockets_in_pods(kind) {
            return false;
        }
        any = true;
    }
    any
}

fn makes_sockets_in_pods(kind: BackendKind) -> bool {
    match kind {
        BackendKind::Kubernetes => true,
        // The Hub connects to the sockets these make on its own machine.
        BackendKind::Systemd | BackendKind::Process | BackendKind::Podman => false,
        #[cfg(feature = "test-kind")]
        BackendKind::Test => false,
    }
}

/// Whether the helper serves backends of this kind. Every kind is named:
/// a new one does not compile until it is placed.
pub fn served_by_helper(kind: BackendKind) -> bool {
    match kind {
        BackendKind::Systemd => true,
        // The kind talks to Podman's socket, and the other to a cluster's
        // API and the agents in its pods; the helper has no part in either.
        BackendKind::Process | BackendKind::Podman | BackendKind::Kubernetes => false,
        #[cfg(feature = "test-kind")]
        BackendKind::Test => false,
    }
}

/// Whether content of the entry's backend runs as the Hub's own user,
/// with nothing between it and the files the Hub can write: the `process`
/// kind, which is for testing only.
pub fn runs_as_hub_user(entry: &BackendConfig) -> bool {
    match entry.kind {
        BackendKind::Process => true,
        // Containers run under the runtime user's id mapping (C76), and
        // pods under the ids of the entry's ranges (stage 6, C18).
        BackendKind::Systemd | BackendKind::Podman | BackendKind::Kubernetes => false,
        #[cfg(feature = "test-kind")]
        BackendKind::Test => false,
    }
}

/// Whether the entry's backend is given by the test that configures it
/// (`startup::build_with_backends`), not built here: the `test` kind of
/// test builds. Never in a release build.
pub fn given_by_test(entry: &BackendConfig) -> bool {
    match entry.kind {
        BackendKind::Systemd
        | BackendKind::Process
        | BackendKind::Podman
        | BackendKind::Kubernetes => false,
        #[cfg(feature = "test-kind")]
        BackendKind::Test => true,
    }
}

/// Whether the entry's backend runs its instances elsewhere, as pods of a
/// cluster the Hub reaches through agents (stage 6): such a kind is made
/// with [`RemoteParts`].
pub fn runs_elsewhere(entry: &BackendConfig) -> bool {
    match entry.kind {
        BackendKind::Kubernetes => true,
        BackendKind::Systemd | BackendKind::Process | BackendKind::Podman => false,
        #[cfg(feature = "test-kind")]
        BackendKind::Test => false,
    }
}

/// The cluster of an entry whose backend runs elsewhere, as the kind
/// itself reaches it; `None` for any other kind. For the operator's
/// commands that look at a cluster's pods while the Hub is stopped
/// (`openseat-hub backend sweep`, C35). `keys_dir` and `api` are as in
/// [`kube_cluster`]; `fence` is the gate of `hub.lock` that the client of a
/// command which changes the cluster carries, as the Hub's does.
pub fn remote_cluster(
    entry: &BackendConfig,
    layout: &Layout,
    keys_dir: &std::path::Path,
    api: Option<&crate::kubernetes::ApiConfig>,
    fence: Option<openseat_types::fence::Fence>,
) -> Result<Option<Arc<dyn crate::remote::cluster::Cluster>>, String> {
    if !runs_elsewhere(entry) {
        return Ok(None);
    }
    let cluster: Arc<dyn crate::remote::cluster::Cluster> =
        kube_cluster(entry, layout, keys_dir, api, fence)?;
    Ok(Some(cluster))
}

/// The cluster of a `kubernetes` entry. Its API is `api` where a test
/// gives one; else the entry's own, under `keys_dir`, where it names
/// `api_server` (a Hub outside the cluster, C82, C83) or `api_kubeconfig`
/// (C98); else as a pod of
/// the cluster reaches it, which outside a cluster is refused. A Hub
/// outside judges its token file here too, so that a file it would not
/// send refuses the start rather than every request after it.
fn kube_cluster(
    entry: &BackendConfig,
    layout: &Layout,
    keys_dir: &std::path::Path,
    api: Option<&crate::kubernetes::ApiConfig>,
    fence: Option<openseat_types::fence::Fence>,
) -> Result<Arc<crate::kubernetes::KubeCluster>, String> {
    use crate::kubernetes::{ApiClient, ApiConfig, KubeCluster, kind};
    let name = &entry.name;
    let settings =
        kind::settings_of(entry, layout).map_err(|why| format!("the backend `{name}`: {why}"))?;
    let api = match (api, entry.kubernetes_api(keys_dir)) {
        (Some(api), _) => ApiConfig {
            namespace: settings.namespace.clone(),
            ..api.clone()
        },
        (None, Some(outside)) => ApiConfig::outside(&outside, &settings.namespace),
        // A kubeconfig (C98, piece 6.4-I) is read and judged here, its
        // context with it: a file the Hub would not use refuses the start.
        (None, None) => match entry.kubernetes_kubeconfig(keys_dir) {
            Some(kubeconfig) => ApiConfig::kubeconfig(&kubeconfig, &settings.namespace)
                .map_err(|why| format!("the backend `{name}`: {why}"))?,
            None => ApiConfig::in_cluster(&settings.namespace)
                .map_err(|e| format!("the backend `{name}`: {e}"))?,
        },
    };
    if api.outside
        && let crate::kubernetes::Access::Tls {
            token_file: Some(file),
            ..
        } = &api.access
    {
        crate::kubernetes::client::check_token_file(file)
            .map_err(|why| format!("the backend `{name}`: {why}"))?;
    }
    Ok(Arc::new(KubeCluster::new(
        Arc::new(ApiClient::new(api).with_fence(fence)),
        settings,
    )))
}

/// What holds the disk a run of `kind` writes, for `check`'s line of
/// information (C140(3)): never a refusal. `None` for a kind with no runs'
/// trees of its own to speak of.
pub fn runs_disk(kind: BackendKind) -> Option<&'static str> {
    match kind {
        BackendKind::Podman => Some(
            "the shim measures a run's work copy and output every 5 s and ends the run past \
             its limits; between two measurements it can write more",
        ),
        BackendKind::Systemd => {
            Some("nothing measures a run's work copy and output before the output is taken")
        }
        _ => None,
    }
}

/// Builds the backend of one entry, and refuses it when it declares what
/// this stage cannot serve (`check_declarations`).
///
/// `builds` are the settings of environment builds, which the Hub makes
/// from its configuration and the content types; the part that names the
/// kind in an environment's key is set here. `slots` are the turns of
/// builds: the Hub makes them once, from `builds.concurrent`, and passes
/// the same to every entry, so that the limit stays one for the Hub.
/// `records` are the Hub's records of backends; the `podman` kind keeps
/// its spaces' container-side ids there (C76). `observe` is set by
/// `openseat-hub check`: a kind that keeps things of its own on the host
/// (the `podman` kind's maintenance) then checks and probes and removes
/// nothing (C134(4)). `run_log_limit` is the runner's limit of a run's
/// log (`runs.log_limit`), which the `podman` kind's log server cuts at
/// with a margin (C139(3), R13). `remote` is what a kind whose instances
/// run elsewhere needs of the Hub; the `kubernetes` kind is not made
/// without it.
#[allow(clippy::too_many_arguments)]
pub fn make(
    config: &HubConfig,
    entry: &BackendConfig,
    layout: &Layout,
    mut builds: BuildSettings,
    slots: &BuildSlots,
    records: Arc<dyn Records>,
    observe: bool,
    run_log_limit: u64,
    remote: Option<&RemoteParts>,
) -> Result<Arc<dyn KindBackend>, String> {
    let backend: Arc<dyn KindBackend> = match entry.kind {
        BackendKind::Process => {
            builds.backend = "process".to_owned();
            Arc::new(
                ProcessBackend::with_slots(
                    layout.clone(),
                    builds,
                    ProcessOptions::default(),
                    slots.clone(),
                )
                .with_output_limits(OutputLimits {
                    size: config.limits.output_size.as_bytes(),
                    files: u64::from(config.limits.output_files),
                }),
            )
        }
        BackendKind::Systemd => Arc::new(systemd(config, layout, builds, slots, &*records)),
        // The kind's settings, its images and the Hub's limits of a
        // bundle; the host as installed (piece 4.3-F).
        BackendKind::Podman => Arc::new(
            crate::podman::PodmanBackend::installed(
                podman_settings(config, entry, layout, builds, slots, observe, run_log_limit)?,
                records,
            )
            // The helper sets the hard quotas of its volumes, and only them.
            .with_volume_quotas(
                HelperClient::for_prefix(layout.prefix()),
                config.storage.project_ids.is_some(),
            ),
        ),
        // Pods of a cluster, each reached through its agent (stage 6).
        BackendKind::Kubernetes => {
            builds.backend = "kubernetes".to_owned();
            Arc::new(
                kubernetes(config, entry, layout, records, observe, remote)?.with_builds(
                    crate::kubernetes::tasks::Work::new(
                        builds,
                        slots.clone(),
                        entry.kubernetes_build_uids(),
                    )
                    .with_build_sizes(
                        config.builds.memory.as_bytes(),
                        ((config.builds.cpu * 1000.0).round() as u64).max(1),
                    )
                    .with_rooms(remote.map(|parts| parts.rooms.clone()).unwrap_or_default())
                    .with_output_limits(OutputLimits {
                        size: config.limits.output_size.as_bytes(),
                        files: u64::from(config.limits.output_files),
                    }),
                ),
            )
        }
        // The kind that only test builds have is never built here: the
        // test gives its fake (`startup::build_with_backends`).
        #[cfg(feature = "test-kind")]
        BackendKind::Test => {
            return Err(format!(
                "the backend `{}` of kind `test` is given by the test that configures it; it \
                 is never built from the configuration",
                entry.name
            ));
        }
    };
    check_declarations(entry.kind, &backend.capabilities())
        .map_err(|why| format!("the backend `{}`: {why}", entry.name))?;
    Ok(backend)
}

/// The `systemd` kind, for the Hub and for its `check`. The records say whether
/// a cache was cleared during a build (RS-22).
fn systemd(
    config: &HubConfig,
    layout: &Layout,
    builds: BuildSettings,
    slots: &BuildSlots,
    records: &dyn Records,
) -> SystemdBackend {
    let backend = SystemdBackend::with_slots(
        layout.clone(),
        HelperClient::for_prefix(layout.prefix()),
        builds,
        slots.clone(),
    )
    .with_volume_settings(VolumeSettings {
        volume_gids: config.isolation.volume_gids.is_some(),
        project_ids: config.storage.project_ids.is_some(),
    });
    match records.still_current() {
        Some(still_current) => backend.with_still_current(still_current),
        None => backend,
    }
}

/// The `kubernetes` kind for `entry` (stage 6, piece 6.1-D1): the client
/// of the cluster's API for the entry's namespace, the settings of its
/// pods and the remote kind's machine over the Hub's rows.
fn kubernetes(
    config: &HubConfig,
    entry: &BackendConfig,
    layout: &Layout,
    records: Arc<dyn Records>,
    observe: bool,
    remote: Option<&RemoteParts>,
) -> Result<crate::kubernetes::KubernetesBackend, String> {
    use crate::kubernetes::kind;
    use crate::remote::authority::{DEFAULT_CERT_LIFE, HubCredentials};
    use crate::remote::machine::RemoteConfig;
    let name = &entry.name;
    let Some(parts) = remote else {
        return Err(format!(
            "the backend `{name}` is of kind `kubernetes`, which only a running Hub makes: it \
             needs the Hub's database and its agent authority"
        ));
    };
    let cluster = kube_cluster(
        entry,
        layout,
        &config.server.keys_dir,
        parts.api.as_ref(),
        parts.fence.clone(),
    )?;
    let mut cfg = RemoteConfig::new(
        name,
        &parts.installation,
        &parts.member_id,
        &parts.owner_name,
    );
    // A Hub that reaches the API from outside the cluster (`api_server`,
    // C82) accepts no agent without the binding of its first certificate,
    // whatever its pod's age (C86).
    cfg.outside = cluster.client().config().outside;
    // `agent_route = "relay"` (C85, C87): every link to an agent goes
    // through the relay named, and the Hub never dials a pod's address.
    // The route is never a silent fallback to `direct`: a relay entry with no
    // usable relay is an error.
    cfg.route = match entry.kubernetes_agent_route() {
        openseat_types::config::AgentRoute::Direct => None,
        openseat_types::config::AgentRoute::Relay => {
            let relay = entry.kubernetes_relay().ok_or_else(|| {
                format!(
                    "the backend `{name}` goes by the relay (the default of a Hub outside) and \
                     has no usable `relay_address`; set it, or set `agent_route = \"direct\"`"
                )
            })?;
            Some(crate::remote::relay::RelayRoute::new(
                relay.address,
                std::time::Duration::from_millis(relay.connect_timeout.as_millis()),
            ))
        }
    };
    // The time a pod has to be pulled and to answer is the least a space
    // may ask for on this backend.
    cfg.startup_timeout = std::time::Duration::from_millis(
        entry
            .start_timeout_floor
            .unwrap_or(openseat_types::config::KUBERNETES_START_TIMEOUT_FLOOR)
            .as_millis(),
    );
    cfg.sweep_start = parts.sweeps.get(name).cloned().unwrap_or_default();
    cfg.fence = parts.fence.clone();
    cfg.stand_down = parts.stand_down;
    cfg.alone = parts.alone;
    // Counted from the rows of every Hub process (C37). A `kubernetes`
    // entry requires both limits; one without them counts here nothing,
    // as its own budget does not either.
    if let Some(max_instances) = entry.max_instances {
        cfg.room = Some(crate::remote::machine::RoomLimits {
            max_instances,
            max_memory: entry.max_memory.map(|m| m.as_bytes()),
        });
    }
    let creds = HubCredentials::new(
        parts.authorities.clone(),
        &parts.member_id,
        &parts.installation,
        DEFAULT_CERT_LIFE,
    );
    let backend = kind::KubernetesBackend::new(
        layout.clone(),
        kind::OnCluster {
            cluster,
            records,
            space_uids: entry.kubernetes_space_uids(),
            build_uids: entry.kubernetes_build_uids(),
            images: config.images.clone(),
            hub_uid: rustix::process::getuid().as_raw(),
        },
        parts.records.clone(),
        parts.holders.clone(),
        creds,
        cfg,
        observe,
    );
    let backend = match &parts.examine {
        Some(given) => backend.examined_with(given.facts.clone(), given.probes.clone()),
        None => backend,
    }
    .with_hub_sockets(parts.hub_sockets.clone());
    parts.gates.add(name, backend.remote());
    Ok(backend)
}

/// The settings of the `podman` kind for `entry`, as [`make`] builds it
/// (also for `openseat-hub detect-interpreters --image`, piece 4.3-I).
#[allow(clippy::too_many_arguments)]
pub fn podman_settings(
    config: &HubConfig,
    entry: &BackendConfig,
    layout: &Layout,
    mut builds: BuildSettings,
    slots: &BuildSlots,
    observe: bool,
    run_log_limit: u64,
) -> Result<crate::podman::kind::Settings, String> {
    builds.backend = "podman".to_owned();
    // F18 of the review of 4.3-F: no settings is an error, never the
    // defaults.
    let podman = entry.podman_settings().ok_or_else(|| {
        format!(
            "the backend `{}` is of kind `podman` and its settings cannot be read",
            entry.name
        )
    })?;
    Ok(crate::podman::kind::Settings {
        name: entry.name.clone(),
        podman,
        images: config.images.clone(),
        layout: layout.clone(),
        keys_dir: config.server.keys_dir.clone(),
        bundle_limits: openseat_shim::Limits {
            max_bytes: config.limits.bundle_size.as_bytes(),
            max_entries: u64::from(config.limits.bundle_files),
            max_depth: openseat_shim::DEPTH_CEILING,
        },
        observe,
        builds,
        slots: slots.clone(),
        build_limits: crate::podman::kind::build_limits(&config.builds),
        output_limits: crate::runs::OutputLimits {
            size: config.limits.output_size.as_bytes(),
            files: u64::from(config.limits.output_files),
        },
        // The runner's limit, as the Hub gives it to the runner (C139(3),
        // R13).
        run_log_limit,
    })
}

/// Refuses what a kind may declare but the Hub cannot serve for it: a
/// backend that runs elsewhere, instances that listen over TCP, and
/// storage the backend mounts. Names each.
///
/// The three belong to the `kubernetes` kind (stage 6, C23) and to it
/// alone, and only together: `location = remote` needs `storage = volume`,
/// `capacity = own`, `file_work = workload` and `listen_modes` with `tcp`
/// (to the agent), and `listen = tcp` and `storage = volume` need
/// `location = remote`. Every other kind is refused all three, by name,
/// but `test`, which may stand for a remote kind under the same rules.
pub fn check_declarations(kind: BackendKind, caps: &Capabilities) -> Result<(), String> {
    let mut refused: Vec<&str> = Vec::new();
    let left_out: Vec<&str> = Protection::ALL
        .into_iter()
        .filter(|p| caps.report(*p).is_none())
        .map(Protection::as_str)
        .collect();
    let left_out = format!(
        "no state for {}: every protection is declared, for instances and builds",
        left_out.join(", ")
    );
    if Protection::ALL.iter().any(|p| caps.report(*p).is_none()) {
        refused.push(left_out.as_str());
    }
    if caps.listen_modes.is_empty() {
        refused.push("no way to listen: an instance must listen somewhere the Hub connects to");
    }
    let remote = caps.location == Location::Remote;
    let tcp = caps.listen_modes.contains(&ListenMode::Tcp);
    let volume = caps.storage == Storage::Volume;
    // An entry of kind `test` stands for the kind a test gives it, a remote
    // one included, and is held to that kind's rules.
    #[cfg(feature = "test-kind")]
    let held_as_cluster = kind == BackendKind::Kubernetes || (kind == BackendKind::Test && remote);
    #[cfg(not(feature = "test-kind"))]
    let held_as_cluster = kind == BackendKind::Kubernetes;
    if held_as_cluster {
        if remote {
            if !volume {
                refused.push("`location = remote` needs `storage = volume`");
            }
            if caps.capacity != Capacity::Own {
                refused.push("`location = remote` needs `capacity = own`");
            }
            if caps.file_work != FileWork::Workload {
                refused.push("`location = remote` needs `file_work = workload`");
            }
            if !tcp {
                refused.push("`location = remote` needs `listen = tcp`, to the agent");
            }
        } else {
            refused.push(
                "kind `kubernetes` must declare `location = remote`, `listen = tcp` and `storage = volume`",
            );
            if tcp {
                refused.push("`listen = tcp` needs `location = remote`");
            }
            if volume {
                refused.push("`storage = volume` needs `location = remote`");
            }
        }
    } else {
        if remote {
            refused.push("`location = remote`: only backends on the Hub's own host are served");
        }
        if tcp {
            refused.push("`listen = tcp`: instances listen on a Unix socket only");
        }
        if volume {
            refused.push("`storage = volume`: only directories on the Hub's host are served");
        }
    }
    if refused.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the kind `{}` declares what this version cannot serve: {}",
            caps.kind,
            refused.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Capacity, Established, FileWork, Output};

    fn caps() -> Capabilities {
        Capabilities::uniform("k", &Established::Tested)
    }

    fn records() -> Arc<dyn Records> {
        Arc::new(crate::set::MemoryRecords::new())
    }

    #[test]
    fn the_layout_has_the_configured_directory_of_volumes() {
        let mut config = HubConfig::default();
        assert_eq!(
            layout(&config).volumes_dir(),
            config.server.data_dir.join("volumes")
        );
        config.storage.volumes_dir = Some("/data/volumes".into());
        assert_eq!(
            layout(&config).volumes_dir(),
            std::path::Path::new("/data/volumes")
        );
    }

    /// The three values of C23 on a declaration that would otherwise be
    /// served.
    fn remote_set() -> Capabilities {
        let mut caps = caps();
        caps.location = Location::Remote;
        caps.storage = Storage::Volume;
        caps.capacity = Capacity::Own;
        caps.file_work = FileWork::Workload;
        caps.listen_modes = vec![ListenMode::Tcp];
        caps
    }

    const OTHER_KINDS: [BackendKind; 3] = [
        BackendKind::Systemd,
        BackendKind::Process,
        BackendKind::Podman,
    ];

    /// The cluster run of 6.3-A: a Hub whose backends are all of the kind
    /// `kubernetes` makes the sockets of its runtime directory only in
    /// pods, each used by the processes of one pod.
    #[test]
    fn only_kubernetes_makes_its_sockets_inside_pods() {
        assert!(sockets_only_in_pods([BackendKind::Kubernetes]));
        assert!(sockets_only_in_pods([
            BackendKind::Kubernetes,
            BackendKind::Kubernetes
        ]));
        for other in OTHER_KINDS {
            assert!(!sockets_only_in_pods([other]), "{other:?}");
            assert!(
                !sockets_only_in_pods([BackendKind::Kubernetes, other]),
                "{other:?}"
            );
        }
        assert!(!sockets_only_in_pods([]));
    }

    #[test]
    fn remote_tcp_and_volume_are_refused_by_name_for_every_kind_but_kubernetes() {
        for kind in OTHER_KINDS {
            assert!(check_declarations(kind, &caps()).is_ok());

            let mut remote = caps();
            remote.location = Location::Remote;
            let err = check_declarations(kind, &remote).unwrap_err();
            assert!(err.contains("location = remote"), "{err}");

            let mut tcp = caps();
            tcp.listen_modes.push(ListenMode::Tcp);
            let err = check_declarations(kind, &tcp).unwrap_err();
            assert!(err.contains("listen = tcp"), "{err}");

            let mut volume = caps();
            volume.storage = Storage::Volume;
            let err = check_declarations(kind, &volume).unwrap_err();
            assert!(err.contains("storage = volume"), "{err}");

            // The whole set is no better for them: all three are named.
            let err = check_declarations(kind, &remote_set()).unwrap_err();
            for named in ["location = remote", "listen = tcp", "storage = volume"] {
                assert!(err.contains(named), "{err}");
            }
        }

        // What a kind may declare.
        let mut accepted = caps();
        accepted.file_work = FileWork::Workload;
        accepted.output = Output::Stream;
        accepted.capacity = Capacity::Own;
        accepted.platforms = vec!["an-image".into()];
        for kind in OTHER_KINDS {
            assert!(check_declarations(kind, &accepted).is_ok());
        }
        // `kubernetes` must declare the whole set: the bare one is refused.
        let err = check_declarations(BackendKind::Kubernetes, &accepted).unwrap_err();
        assert!(err.contains("must declare `location = remote`"), "{err}");
    }

    #[test]
    fn the_three_values_are_accepted_as_a_set_for_kubernetes_and_each_alone_is_refused() {
        let kubernetes = BackendKind::Kubernetes;
        assert!(check_declarations(kubernetes, &remote_set()).is_ok());
        // Listening on a Unix socket as well as to the agent is no harm.
        let mut both = remote_set();
        both.listen_modes.push(ListenMode::Unix);
        assert!(check_declarations(kubernetes, &both).is_ok());

        // Each alone.
        let mut remote = caps();
        remote.location = Location::Remote;
        let err = check_declarations(kubernetes, &remote).unwrap_err();
        for needs in [
            "storage = volume",
            "capacity = own",
            "file_work = workload",
            "listen = tcp",
        ] {
            assert!(err.contains(needs), "{err}");
        }
        let mut tcp = caps();
        tcp.listen_modes.push(ListenMode::Tcp);
        let err = check_declarations(kubernetes, &tcp).unwrap_err();
        assert!(
            err.contains("`listen = tcp` needs `location = remote`"),
            "{err}"
        );
        let mut volume = caps();
        volume.storage = Storage::Volume;
        let err = check_declarations(kubernetes, &volume).unwrap_err();
        assert!(
            err.contains("`storage = volume` needs `location = remote`"),
            "{err}"
        );

        // The set with one of its four companions missing.
        let mut no_volume = remote_set();
        no_volume.storage = Storage::Path;
        assert!(check_declarations(kubernetes, &no_volume).is_err());
        let mut no_own = remote_set();
        no_own.capacity = Capacity::Host;
        assert!(check_declarations(kubernetes, &no_own).is_err());
        let mut no_workload = remote_set();
        no_workload.file_work = FileWork::Backend;
        assert!(check_declarations(kubernetes, &no_workload).is_err());
        let mut no_tcp = remote_set();
        no_tcp.listen_modes = vec![ListenMode::Unix];
        assert!(check_declarations(kubernetes, &no_tcp).is_err());

        // The rest of the checks still hold for it.
        let mut short = remote_set();
        short
            .protections
            .retain(|r| r.protection != Protection::DistinctIdentity);
        assert!(check_declarations(kubernetes, &short).is_err());
    }

    #[test]
    fn each_kind_of_the_configuration_is_built_with_its_declarations() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        let config = HubConfig::default();
        // Read from text, so that keys added to an entry need no change here.
        let entry = |kind: &str| -> BackendConfig {
            toml::from_str(&format!(
                "name = \"here\"\nkind = \"{kind}\"\ndefault = true"
            ))
            .unwrap()
        };
        let process = make(
            &config,
            &entry("process"),
            &layout,
            BuildSettings::default(),
            &BuildSlots::new(2),
            records(),
            false,
            openseat_types::spec::RUN_LOG_LIMIT,
            None,
        )
        .unwrap();
        let caps = process.capabilities();
        assert_eq!(caps.kind, "process");
        assert!(caps.testing_only);
        let systemd = make(
            &config,
            &entry("systemd"),
            &layout,
            BuildSettings::default(),
            &BuildSlots::new(2),
            records(),
            false,
            openseat_types::spec::RUN_LOG_LIMIT,
            None,
        )
        .unwrap();
        let caps = systemd.capabilities();
        assert_eq!(caps.kind, "systemd");
        assert!(!caps.testing_only);
        assert!(!systemd.kind_version().is_empty());
        // `podman` is built since piece 4.3-F: its declarations before it
        // is established, every protection pending.
        let podman = make(
            &config,
            &entry("podman"),
            &layout,
            BuildSettings::default(),
            &BuildSlots::new(2),
            records(),
            false,
            openseat_types::spec::RUN_LOG_LIMIT,
            None,
        )
        .unwrap();
        let caps = podman.capabilities();
        assert_eq!(caps.kind, "podman");
        assert!(!caps.testing_only);
        assert_eq!(caps.file_work, crate::backend::FileWork::Workload);
        assert!(
            caps.protections
                .iter()
                .all(|r| matches!(r.instances, crate::backend::Established::Pending { .. }))
        );
    }

    const KUBERNETES: &str = "name = \"here\"\nkind = \"kubernetes\"\ndefault = true\n\
        namespace = \"content\"\nvolume_claim = \"data\"\n\
        agent_image = \"registry.example.com/openseat/agent@sha256:\
        0000000000000000000000000000000000000000000000000000000000000000\"\n\
        architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"4GiB\"";

    fn remote_parts() -> RemoteParts {
        use crate::remote::authority::{Authorities, AuthorityKey, AuthoritySet};
        let key = AuthorityKey::generate("test authority").unwrap();
        RemoteParts {
            records: Arc::new(crate::remote::records::MemRecords::new()),
            holders: Arc::new(crate::remote::records::OnlyMember),
            authorities: Authorities::new(AuthoritySet::single(key)),
            installation: "inst".to_owned(),
            member_id: "member-1".to_owned(),
            owner_name: "hub-0".to_owned(),
            sweeps: BTreeMap::new(),
            gates: crate::remote::machine::SweepGates::default(),
            // No cluster is asked: the address is of the documentation's
            // range.
            api: Some(crate::kubernetes::ApiConfig::plain("192.0.2.1", 1, "")),
            rooms: crate::kubernetes::tasks::PodRooms::default(),
            hub_sockets: crate::remote::hub_socket::HubSocketEntry::default(),
            examine: None,
            fence: None,
            stand_down: false,
            alone: false,
        }
    }

    /// [6.1-D1] The factory makes the `kubernetes` kind from its entry,
    /// with the three values of C23 together, and still refuses each of
    /// them alone and on any other kind.
    #[tokio::test]
    async fn a_kubernetes_entry_is_made_with_its_three_values_and_each_alone_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let entry: BackendConfig = toml::from_str(KUBERNETES).unwrap();
        assert_eq!(entry.kind, BackendKind::Kubernetes);
        let make_with = |remote: Option<&RemoteParts>| {
            make(
                &HubConfig::default(),
                &entry,
                &layout,
                BuildSettings::default(),
                &BuildSlots::new(2),
                records(),
                false,
                openseat_types::spec::RUN_LOG_LIMIT,
                remote,
            )
        };
        let parts = remote_parts();
        let backend = make_with(Some(&parts)).unwrap();
        let caps = backend.capabilities();
        assert_eq!(caps.kind, "kubernetes");
        assert_eq!(caps.location, Location::Remote);
        assert_eq!(caps.listen_modes, vec![ListenMode::Tcp]);
        assert_eq!(caps.storage, Storage::Volume);
        assert_eq!(caps.capacity, Capacity::Own);
        assert_eq!(caps.file_work, FileWork::Workload);
        assert_eq!(caps.output, Output::File);
        // The agent of each pod holds the moving deadline (6.3-B).
        assert!(caps.moving_deadline && !caps.testing_only);
        check_declarations(BackendKind::Kubernetes, &caps).unwrap();
        // Nothing is probed yet: only what follows from the rows holds.
        for report in &caps.protections {
            let lasting = report.protection == Protection::SurvivesHubRestart;
            assert_eq!(report.instances.is_present(), lasting, "{report:?}");
        }
        assert!(!caps.unprotected());
        // C50: each pod counts the agent's memory in `max_memory`.
        assert_eq!(caps.instance_memory, 64 * 1024 * 1024);
        // The gate of the backend's sweep is where the Hub shows it from.
        assert_eq!(
            parts.gates.get("here"),
            Some(crate::remote::machine::SweepGate::Waiting)
        );
        assert_eq!(parts.gates.get("none"), None);

        // Each of the three alone is refused, on this kind and on another.
        for strip in 0..3 {
            let mut alone = caps.clone();
            match strip {
                0 => alone.location = Location::Node,
                1 => alone.listen_modes = vec![ListenMode::Unix],
                _ => alone.storage = Storage::Path,
            }
            let err = check_declarations(BackendKind::Kubernetes, &alone).unwrap_err();
            assert!(err.contains("needs"), "{strip}: {err}");
        }
        let err = check_declarations(BackendKind::Podman, &caps).unwrap_err();
        for value in [
            "`location = remote`",
            "`listen = tcp`",
            "`storage = volume`",
        ] {
            assert!(err.contains(value), "{err}");
        }

        // Without the Hub's rows and authority the kind is not made, and
        // neither outside a cluster when no address is given.
        let refused = make_with(None).err().unwrap();
        assert!(
            refused.contains("`here`") && refused.contains("database"),
            "{refused}"
        );
        if std::env::var_os("KUBERNETES_SERVICE_HOST").is_none() {
            let outside = RemoteParts { api: None, ..parts };
            let refused = make_with(Some(&outside)).err().unwrap();
            assert!(refused.contains("does not run in a cluster"), "{refused}");
        }
        assert!(!runs_as_hub_user(&entry) && !given_by_test(&entry));
        assert!(!served_by_helper(entry.kind));
    }

    /// [6.4-B] An entry that names `api_server` is made outside a cluster
    /// with the API of its keys (C82, C83), in place of the service
    /// account's; its token file is judged at the start, and a file wider
    /// than 0600 or missing refuses the start, naming it. The sweep's
    /// cluster is made the same way.
    #[tokio::test]
    async fn an_entry_with_api_server_is_made_outside_a_cluster_with_its_keys() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let keys = dir.path().join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        std::fs::write(keys.join("ca.crt"), "not read at the start").unwrap();
        let token = keys.join("token");
        std::fs::write(&token, "token-one\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut config = HubConfig::default();
        config.server.keys_dir = keys.clone();
        let entry: BackendConfig = toml::from_str(&format!(
            "{KUBERNETES}\napi_server = \"https://192.0.2.20:6443\"\n\
             api_ca_file = \"ca.crt\"\napi_token_file = \"token\"\n\
             agent_route = \"direct\""
        ))
        .unwrap();
        let parts = RemoteParts {
            api: None,
            ..remote_parts()
        };
        let make_with = |remote: &RemoteParts| {
            make(
                &config,
                &entry,
                &layout,
                BuildSettings::default(),
                &BuildSlots::new(2),
                records(),
                false,
                openseat_types::spec::RUN_LOG_LIMIT,
                Some(remote),
            )
        };
        // Wherever the test runs, in a pod or not: the entry's API is used.
        let backend = make_with(&parts).unwrap();
        assert_eq!(backend.capabilities().kind, "kubernetes");
        let cluster = kube_cluster(&entry, &layout, &keys, None, None).unwrap();
        let api = cluster.client().config();
        assert!(api.outside);
        assert_eq!((api.host.as_str(), api.port), ("192.0.2.20", 6443));
        assert_eq!(api.namespace, "content");
        assert_eq!(
            api.access,
            crate::kubernetes::Access::Tls {
                ca_file: keys.join("ca.crt"),
                token_file: Some(token.clone()),
            }
        );
        assert!(
            remote_cluster(&entry, &layout, &keys, None, None)
                .unwrap()
                .is_some()
        );

        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
        for refused in [
            make_with(&parts).err().unwrap(),
            remote_cluster(&entry, &layout, &keys, None, None)
                .err()
                .unwrap(),
        ] {
            assert!(
                refused.contains("`here`")
                    && refused.contains(&token.display().to_string())
                    && refused.contains("0644"),
                "{refused}"
            );
        }
        std::fs::remove_file(&token).unwrap();
        let refused = make_with(&parts).err().unwrap();
        assert!(refused.contains(&token.display().to_string()), "{refused}");
    }

    /// [6.4-I] An entry that names `api_kubeconfig` is made outside a
    /// cluster with the server of the kubeconfig's context (C98): its file
    /// is read and judged at the start, so that a file wider than 0600, a
    /// context it does not have or a refused field refuses the start,
    /// naming the file. The agents are the ones of a Hub outside (C86).
    #[tokio::test]
    async fn an_entry_with_a_kubeconfig_is_made_outside_a_cluster_from_its_context() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let keys = dir.path().join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        let file = keys.join("kubeconfig");
        let text = "clusters:\n- name: c\n  cluster:\n    server: https://192.0.2.20:6443\n    \
                    certificate-authority-data: Y2E=\n\
                    contexts:\n- name: hub\n  context: {cluster: c, user: u}\n\
                    current-context: hub\n\
                    users:\n- name: u\n  user: {token: t0ken}\n";
        std::fs::write(&file, text).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut config = HubConfig::default();
        config.server.keys_dir = keys.clone();
        let entry: BackendConfig = toml::from_str(&format!(
            "{KUBERNETES}\napi_kubeconfig = \"kubeconfig\"\nagent_route = \"direct\""
        ))
        .unwrap();
        let parts = RemoteParts {
            api: None,
            ..remote_parts()
        };
        let make_with = |entry: &BackendConfig| {
            make(
                &config,
                entry,
                &layout,
                BuildSettings::default(),
                &BuildSlots::new(2),
                records(),
                false,
                openseat_types::spec::RUN_LOG_LIMIT,
                Some(&parts),
            )
        };
        let backend = make_with(&entry).unwrap();
        assert_eq!(backend.capabilities().kind, "kubernetes");
        let cluster = kube_cluster(&entry, &layout, &keys, None, None).unwrap();
        let api = cluster.client().config();
        assert!(api.outside);
        assert_eq!((api.host.as_str(), api.port), ("192.0.2.20", 6443));
        assert_eq!(api.namespace, "content");
        assert_eq!(
            api.access,
            crate::kubernetes::Access::Kubeconfig {
                file: file.clone(),
                context: None,
            }
        );

        let mut other = entry.clone();
        other.api_context = Some("absent".into());
        let refused = make_with(&other).err().unwrap();
        assert!(
            refused.contains("`here`") && refused.contains("absent"),
            "{refused}"
        );
        std::fs::write(
            &file,
            text.replace(
                "user: {token: t0ken}",
                "user: {auth-provider: {name: oidc}}",
            ),
        )
        .unwrap();
        let refused = make_with(&entry).err().unwrap();
        assert!(refused.contains("auth-provider"), "{refused}");
        std::fs::write(&file, text).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        for refused in [
            make_with(&entry).err().unwrap(),
            remote_cluster(&entry, &layout, &keys, None, None)
                .err()
                .unwrap(),
        ] {
            assert!(
                refused.contains(&file.display().to_string()) && refused.contains("0644"),
                "{refused}"
            );
        }
    }

    /// A row of a pod whose record of what was sent is `sent_pod`.
    fn row_sent(sent_pod: Option<&str>) -> openseat_types::remote::RemoteInstance {
        use openseat_types::id::{InstanceId, SpaceId, VersionId};
        use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
        RemoteInstance {
            id: InstanceId::new(),
            backend: "here".to_owned(),
            member_id: "member-1".to_owned(),
            owner_name: "hub-0".to_owned(),
            owner_epoch: 1,
            kind: RemoteKind::Instance,
            space_id: SpaceId::new(),
            version_id: VersionId::new(),
            spec_hash: "h".to_owned(),
            run_id: None,
            bound_user_id: None,
            uid: 100_007,
            nonce: "n".to_owned(),
            state: RemoteState::Starting,
            started_at: 1,
            asked_at: Some(2),
            pod_uid: Some("u".to_owned()),
            address: Some("192.0.2.30:7443".to_owned()),
            cert_fingerprint: None,
            image_id: None,
            trusted: Vec::new(),
            authority: None,
            exit_code: None,
            exit_reason: None,
            ended_at: None,
            finish: None,
            reason: None,
            reason_detail: None,
            sent_pod: sent_pod.map(str::to_owned),
        }
    }

    /// [6.4-C] C86 through the configuration: a `kubernetes` entry with
    /// `api_server` (a Hub outside the cluster, 6.4-B) makes a backend
    /// that accepts no agent without the binding, for a pod made before
    /// the binding or since; an entry without it (inside) accepts one
    /// only for a pod whose record has no `binds`, and none for a pod
    /// recorded since or a record it cannot read. The refusal itself, the
    /// pod deleted with `backend.agent_unbound`, is `remote_machine`'s.
    #[tokio::test]
    async fn the_entrys_place_decides_whether_an_agent_without_a_binding_is_accepted() {
        use crate::remote::cluster::Sent;
        use crate::remote::machine::accepts_unbound;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let keys = dir.path().join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        std::fs::write(keys.join("ca.crt"), "not read at the start").unwrap();
        let token = keys.join("token");
        std::fs::write(&token, "token-one\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut config = HubConfig::default();
        config.server.keys_dir = keys.clone();

        let sent = |binds: bool| {
            Sent {
                pod: serde_json::json!({}),
                expected: Default::default(),
                binds,
            }
            .to_text()
            .unwrap()
        };
        let made_before = row_sent(Some(&sent(false)));
        let made_since = row_sent(Some(&sent(true)));
        let unreadable = row_sent(Some("not a record"));
        let unrecorded = row_sent(None);
        // A record written before 6.4-C has no `binds` at all.
        let mut older: serde_json::Value = serde_json::from_str(&sent(false)).unwrap();
        older.as_object_mut().unwrap().remove("binds");
        let made_before_older = row_sent(Some(&older.to_string()));

        let build = |entry: &BackendConfig, parts: &RemoteParts| {
            kubernetes(&config, entry, &layout, records(), false, Some(parts)).unwrap()
        };

        // Outside: the entry's own API, whatever the parts give.
        let outside_entry: BackendConfig = toml::from_str(&format!(
            "{KUBERNETES}\napi_server = \"https://192.0.2.20:6443\"\n\
             api_ca_file = \"ca.crt\"\napi_token_file = \"token\"\n\
             agent_route = \"direct\""
        ))
        .unwrap();
        let outside = build(
            &outside_entry,
            &RemoteParts {
                api: None,
                ..remote_parts()
            },
        );
        assert!(outside.remote().config().outside);
        for row in [
            &made_before,
            &made_before_older,
            &made_since,
            &unreadable,
            &unrecorded,
        ] {
            assert!(
                !accepts_unbound(outside.remote().config().outside, row),
                "{:?}",
                row.sent_pod
            );
        }

        // Inside: an entry without `api_server`.
        let inside_entry: BackendConfig = toml::from_str(KUBERNETES).unwrap();
        let inside = build(&inside_entry, &remote_parts());
        assert!(!inside.remote().config().outside);
        let accepts = |row| accepts_unbound(inside.remote().config().outside, row);
        assert!(accepts(&made_before));
        assert!(accepts(&made_before_older));
        assert!(!accepts(&made_since));
        assert!(!accepts(&unreadable));
        assert!(!accepts(&unrecorded));
    }

    /// [6.4-E] C87 through the configuration: an outside entry with
    /// `agent_route = "relay"` makes a backend whose links go through the
    /// relay at `relay_address` with its answer time; `direct` makes none, and
    /// the default with no address is an error.
    #[tokio::test]
    async fn an_entry_that_goes_by_the_relay_makes_a_backend_with_its_route() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let keys = dir.path().join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        std::fs::write(keys.join("ca.crt"), "not read at the start").unwrap();
        let token = keys.join("token");
        std::fs::write(&token, "token-one\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut config = HubConfig::default();
        config.server.keys_dir = keys;
        let outside = format!(
            "{KUBERNETES}\napi_server = \"https://192.0.2.20:6443\"\n\
             api_ca_file = \"ca.crt\"\napi_token_file = \"token\""
        );
        let route_result = |more: &str| {
            let entry: BackendConfig = toml::from_str(&format!("{outside}\n{more}")).unwrap();
            kubernetes(
                &config,
                &entry,
                &layout,
                records(),
                false,
                Some(&remote_parts()),
            )
            .map(|backend| backend.remote().config().route.clone())
        };
        let route_of = |more: &str| route_result(more).unwrap();
        // The default of a Hub outside is the relay, and with no address it
        // is an error, never a quiet fall back to the pods' addresses (the
        // load refuses it earlier; a configuration built by hand is refused
        // here).
        let refused = route_result("").map(drop).unwrap_err();
        assert!(refused.contains("relay_address"), "{refused}");
        assert!(
            route_of("relay_connect_timeout = \"3s\"\nrelay_address = \"192.0.2.30:30444\"")
                .is_some()
        );
        assert!(route_of("agent_route = \"direct\"").is_none());
        let route = route_of(
            "agent_route = \"relay\"\nrelay_address = \"192.0.2.30:30444\"\n\
             relay_connect_timeout = \"20s\"",
        )
        .expect("a route");
        assert_eq!(route.addr, "192.0.2.30:30444".parse().unwrap());
        assert_eq!(route.open_timeout, std::time::Duration::from_secs(20));
        let default_wait =
            route_of("agent_route = \"relay\"\nrelay_address = \"192.0.2.30:30444\"").unwrap();
        assert_eq!(
            default_wait.open_timeout,
            std::time::Duration::from_secs(10)
        );
    }

    #[test]
    fn what_each_kind_is_placed_as() {
        let entry = |kind: &str| -> BackendConfig {
            toml::from_str(&format!(
                "name = \"here\"\nkind = \"{kind}\"\ndefault = true"
            ))
            .unwrap()
        };
        let podman = entry("podman");
        assert!(!runs_as_hub_user(&podman));
        assert!(!given_by_test(&podman));
        assert!(!served_by_helper(podman.kind));
        assert!(runs_as_hub_user(&entry("process")));
        assert!(served_by_helper(entry("systemd").kind));
    }

    #[test]
    fn the_cap_of_the_configuration_is_the_runtime_s_list() {
        // C116(3): the configuration refuses a `podman` entry that can hold
        // more containers than the kind lists from Podman at once.
        assert_eq!(
            usize::try_from(openseat_types::config::PODMAN_MAX_CONTAINERS).unwrap(),
            crate::podman::spec::MAX_LISTED_CONTAINERS
        );
        // C120(2): the maintenance containers that may be left over are
        // within the reserve the count gives maintenance, probes and
        // self-tests, with room left for those under way.
        let reserve = usize::try_from(openseat_types::config::PODMAN_OTHER_CONTAINERS).unwrap();
        assert_eq!(crate::podman::maint::MAX_LEFT_OVER, 8);
        assert!(crate::podman::maint::MAX_LEFT_OVER + 24 <= reserve);
    }

    #[test]
    fn a_declaration_that_leaves_a_protection_out_or_cannot_listen_is_refused() {
        let mut short = caps();
        short
            .protections
            .retain(|r| r.protection != Protection::DistinctIdentity);
        let err = check_declarations(BackendKind::Process, &short).unwrap_err();
        assert!(err.contains("no state for distinct_identity"), "{err}");
        // And read on its own, it is not protected.
        assert!(short.unprotected());

        let mut deaf = caps();
        deaf.listen_modes.clear();
        let err = check_declarations(BackendKind::Process, &deaf).unwrap_err();
        assert!(err.contains("no way to listen"), "{err}");
    }

    #[tokio::test]
    async fn every_backend_takes_its_builds_turn_from_the_hubs_one_limit() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        let slots = BuildSlots::new(1);
        let process = ProcessBackend::with_slots(
            layout.clone(),
            BuildSettings::default(),
            ProcessOptions::default(),
            slots.clone(),
        );
        let systemd = SystemdBackend::with_slots(
            layout,
            HelperClient::default(),
            BuildSettings::default(),
            slots.clone(),
        );
        assert!(process.env_builder().slots().shared_with(&slots));
        assert!(systemd.env_builder().slots().shared_with(&slots));
        // A turn taken on one backend's builder is gone for the other's.
        let held = process
            .env_builder()
            .slots()
            .take(crate::env::TurnKind::Common)
            .await
            .unwrap();
        assert_eq!(systemd.env_builder().slots().available(), 0);
        drop(held);
        assert_eq!(systemd.env_builder().slots().available(), 1);
        // Separate backends made without shared turns do not share.
        let alone = ProcessBackend::new(
            Layout::new(dir.path().join("x"), dir.path().join("y")),
            BuildSettings::default(),
        );
        assert!(!alone.env_builder().slots().shared_with(&slots));
    }
}
