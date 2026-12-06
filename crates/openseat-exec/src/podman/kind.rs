//! The `podman` kind (piece 4.3-F): instances in rootless containers of
//! the runtime user, reached through Podman's API.
//!
//! *   **Establishment** ([`Backend::establish`]): the checks of the
//!     host and of the runtime ([`check::run`], C71, C100, C106), the
//!     ids the records hold (C125(2)), the image maintenance runs in, the
//!     service's limits (one probe container; made and inspected but
//!     never started when the record is taken), the protections
//!     (the probes of [`establish`], unless `establish_needed` took the
//!     record, C83), the maintenance's start ([`trees::start`]) and the
//!     log watcher (C96). A refusal is `backend.runtime_refused` and a
//!     socket that does not answer `backend.runtime_unavailable`; either
//!     leaves every protection `Pending` and starts nothing.
//! *   **Instances**: one container each, named `openseat-<instance id>`,
//!     labelled with the Hub's label and the instance's metadata (so that
//!     `list` reads them back from Podman, which content cannot change).
//!     Its bundle is archived into an operation directory and unpacked by
//!     maintenance into `data/bundles/<space>/<instance id>`, its own copy,
//!     removed at the stop. Its runtime directory, environment file and
//!     Hub socket carry C91's entries ([`rundir`]).
//! *   **Paths.** The deployer names the Hub's own paths (its runtime
//!     directory, the space's data, the bundle, the environment). A
//!     container sees the kind's trees at fixed paths ([`DATA_ROOT`],
//!     [`RUN_ROOT`]), so those prefixes are put in place of the Hub's in
//!     the command, the environment and the working directory.
//! *   **Status** by C97 ([`lifetime`]): only positive evidence of loss.
//! *   **Spaces**: made and removed by maintenance; a space's removal finds
//!     what is its by ownership (C132(3)).
//!
//! Builds and runs answer `Unsupported` until 4.3-G and 4.3-H.

use crate::backend::{
    Backend, Capabilities, Check, EnvironmentRef, EnvironmentSpec, Established, ExitReason,
    FileWork, FoundImage, HubSocketPlace, InstanceRef, LastEstablished, ListedInstance, ListenMode,
    Location, LogSink, Output, ProbeResult, ProtectionReport, RunRef, Status, Storage, io_error,
    unknown_instance,
};
use crate::connect::{self, Owner};
use crate::logs::{self, LogStream};
use crate::podman::api::{self, ApiError, Client, ContainerInspect, Info};
use crate::podman::check::{self, Host, Refusal};
use crate::podman::drift::{self, ServiceLimits};
use crate::podman::establish::{self, Probing, Undecided};
use crate::podman::lifetime::{self, Conmon};
use crate::podman::maint::{
    self, Maint, MaintError, MaintImage, MaintLimits, MaintOp, RUNTIME_ID, Runtime, Tree,
};
use crate::podman::spec::{
    self, ContainerPlan, DATA_ROOT, HUB_LABEL, ImageEnv, Mount, Net, ROLE_LABEL, RUN_ROOT, Role,
};
use crate::podman::transfer::{Transfer, TransferError};
use crate::podman::{ids, netrules, rundir, trees};
use crate::set::Records;
use openseat_types::config::{ImageConfig, PodmanConfig};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::ProbeCheck;
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::paths::{HUB_SOCKET_NAME, Layout, SOCKET_NAME};
use openseat_types::podman::{check_stored_uids, socket_dir};
use openseat_types::settings::Network;
use openseat_types::spec::{InstanceMetadata, InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UnixStream;

/// The kind's name.
pub const KIND: &str = "podman";

/// The labels an instance's container carries besides [`HUB_LABEL`] and
/// [`ROLE_LABEL`]: its metadata, read back by `list`.
pub const SPACE_LABEL: &str = "openseat.space";
pub const INSTANCE_LABEL: &str = "openseat.instance";
pub const VERSION_LABEL: &str = "openseat.version";
pub const SPEC_HASH_LABEL: &str = "openseat.spec-hash";
pub const STARTED_LABEL: &str = "openseat.started-at";
pub const USER_LABEL: &str = "openseat.user";

/// The log watcher (C96): every 2 s each log file over 16 MiB keeps its
/// last 16 MiB of data in a first generation, three generations at most.
pub const LOG_WATCH: Duration = Duration::from_secs(2);
pub const LOG_MAX_BYTES: u64 = 16 << 20;
pub const LOG_KEEP: u32 = 3;

/// How long the crossing of a bundle into the runtime's tree may take.
pub const BUNDLE_LIMIT: Duration = Duration::from_secs(300);

/// How long a space's removal may take, every step together.
pub const REMOVE_SPACE_LIMIT: Duration = Duration::from_secs(300);

/// What an instance's runtime waits after the stop signal when the Hub
/// itself does not stop it.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// The command that repairs Podman's state after the user manager
/// restarted (C79, C98).
pub const RECOVER: &str = "openseat-hub containers recover --print";

/// The note on a backend whose allowed network reached something (C92):
/// a start with `allow` is refused. Kept in the record's note, and found
/// there again when the record is taken (`establish_needed`).
pub const ALLOW_REFUSED: &str = "`allow` is refused on this backend";

/// What the kind is built from.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The entry's name.
    pub name: String,
    pub podman: PodmanConfig,
    /// `[[images]]`: the platforms, and the image maintenance runs in.
    pub images: Vec<ImageConfig>,
    pub layout: Layout,
    /// What a bundle may hold (`limits.bundle_size`, `bundle_files`).
    pub bundle_limits: openseat_shim::Limits,
}

impl Settings {
    /// The value of [`HUB_LABEL`] on every container of this Hub's: no
    /// installation id exists, so it is made from the Hub's data
    /// directory, which one Hub alone holds.
    pub fn hub_label(&self) -> String {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(self.layout.data_dir().as_os_str().as_encoded_bytes());
        let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        format!("hub-{hex}")
    }
}

/// What the kind holds once established.
#[derive(Debug)]
struct Live {
    client: Client,
    info: Info,
    runtime: (u32, u32),
    maint: Maint,
    service: ServiceLimits,
    setup: bool,
}

/// What the kind declares, and what it was told.
#[derive(Debug)]
struct State {
    protections: Vec<ProtectionReport>,
    attempts: Option<Vec<ProbeCheck>>,
    kind_version: String,
    /// What `check` found that the operator should know.
    warnings: Vec<String>,
    /// Why `allow` is refused, when it is.
    allow_refused: Option<String>,
    /// The error of the last establishment that did not pass.
    refused: Option<Error>,
    /// The record `establish_needed` decided to take.
    adopted: Option<LastEstablished>,
    /// The peer's process id and start time.
    peer: Option<(i32, Option<u64>)>,
    /// The user manager restarted: said until the next establishment.
    peer_changed: Option<String>,
}

/// The containers C97 is deciding about.
#[derive(Debug, Default)]
struct Lifetimes {
    /// conmon's start time first seen, by container name.
    conmon: HashMap<String, u64>,
    /// Deleted with force since conmon was gone (or the manager
    /// restarted); lost once the scope is empty. Name to container id.
    ending: HashMap<String, String>,
    /// Marked for replacement: the manager restarted under them.
    replace: BTreeSet<String>,
    /// Being started now: housekeeping leaves them.
    starting: BTreeSet<String>,
    /// The host id each instance's socket belongs to.
    owners: HashMap<InstanceId, u32>,
}

/// The backend.
pub struct PodmanBackend {
    settings: Settings,
    hub_label: String,
    host: Host,
    records: Arc<dyn Records>,
    state: Mutex<State>,
    live: Mutex<Option<Arc<Live>>>,
    lifetimes: Mutex<Lifetimes>,
    establishing: tokio::sync::Mutex<()>,
    housekeeping: tokio::sync::Mutex<()>,
    watcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl std::fmt::Debug for PodmanBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PodmanBackend")
            .field("name", &self.settings.name)
            .finish_non_exhaustive()
    }
}

impl Drop for PodmanBackend {
    fn drop(&mut self) {
        if let Some(task) = lock(&self.watcher).take() {
            task.abort();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The container of an instance.
pub fn container_name(id: &InstanceId) -> String {
    format!("openseat-{id}")
}

/// The log file of a container, in the kind's `logs`.
pub fn log_name(container: &str) -> String {
    format!("{container}.log")
}

/// The image's own `PATH` and `LANG` (C93).
pub fn image_env(env: &[String]) -> ImageEnv {
    let get = |key: &str| {
        env.iter()
            .find_map(|e| e.strip_prefix(key)?.strip_prefix('='))
            .map(str::to_owned)
    };
    ImageEnv {
        path: get("PATH").unwrap_or_else(|| {
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
        }),
        lang: get("LANG"),
    }
}

/// Puts the container's paths in place of the Hub's: each pair is a
/// prefix of the Hub's and the container's path for it; a prefix counts
/// only where it ends a path or is followed by `/`.
pub fn translate(pairs: &[(String, String)], text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'next: while !rest.is_empty() {
        for (from, to) in pairs {
            if from.is_empty() {
                continue;
            }
            if let Some(after) = rest.strip_prefix(from.as_str())
                && (after.is_empty() || after.starts_with('/'))
            {
                out.push_str(to);
                rest = after;
                continue 'next;
            }
        }
        let mut chars = rest.chars();
        if let Some(c) = chars.next() {
            out.push(c);
        }
        rest = chars.as_str();
    }
    out
}

/// The size of an instance's `/tmp`: a quarter of its memory, from 1 MiB
/// to 1 GiB; it counts in the memory limit (C80).
pub fn tmp_bytes(memory: u64) -> u64 {
    (memory / 4).clamp(1 << 20, 1 << 30)
}

fn api_code(e: &ApiError) -> ErrorCode {
    match e {
        ApiError::Unavailable(_) | ApiError::Timeout { .. } | ApiError::LeftOver { .. } => {
            ErrorCode::BackendRuntimeUnavailable
        }
        ApiError::ImageUnusable(_) => ErrorCode::BackendImageUnusable,
        _ => ErrorCode::BackendRuntimeRefused,
    }
}

impl PodmanBackend {
    /// The kind on `host`, with the records the space ids are kept in.
    pub fn new(settings: Settings, host: Host, records: Arc<dyn Records>) -> PodmanBackend {
        let hub_label = settings.hub_label();
        PodmanBackend {
            hub_label,
            host,
            records,
            state: Mutex::new(State {
                protections: establish::pending(
                    "not established yet; `openseat-hub check` probes each protection",
                ),
                attempts: None,
                kind_version: String::new(),
                warnings: Vec::new(),
                allow_refused: None,
                refused: None,
                adopted: None,
                peer: None,
                peer_changed: None,
            }),
            live: Mutex::new(None),
            lifetimes: Mutex::new(Lifetimes::default()),
            establishing: tokio::sync::Mutex::new(()),
            housekeeping: tokio::sync::Mutex::new(()),
            watcher: Mutex::new(None),
            settings,
        }
    }

    /// The installed host's kind.
    pub fn installed(settings: Settings, records: Arc<dyn Records>) -> PodmanBackend {
        PodmanBackend::new(settings, Host::installed(), records)
    }

    fn name(&self) -> &str {
        &self.settings.name
    }

    fn live(&self) -> Result<Arc<Live>> {
        if let Some(live) = lock(&self.live).clone() {
            return Ok(live);
        }
        Err(lock(&self.state).refused.clone().unwrap_or_else(|| {
            Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                format!(
                    "the backend `{}` is not established yet: nothing starts on it until its \
                     checks have passed",
                    self.name()
                ),
            )
        }))
    }

    /// A failed call of the API as the Hub reports it. After a restart of
    /// the user manager, the command that repairs Podman's state is named.
    fn api_error(&self, what: &str, e: &ApiError) -> Error {
        let code = api_code(e);
        let mut text = format!("{what}: {e}");
        if code == ErrorCode::BackendRuntimeUnavailable && lock(&self.state).peer_changed.is_some()
        {
            text.push_str(&format!(
                ". The runtime user's manager restarted; if Podman does not answer again, root \
                 runs what `{RECOVER}` prints"
            ));
        }
        Error::new(code, text)
    }

    fn maint_error(&self, what: &str, e: MaintError) -> Error {
        match e {
            MaintError::Busy { why, detail } => {
                tracing::info!(backend = %self.name(), "{what}: busy ({detail})");
                crate::error::busy(what, format!("{what}: {why}"))
            }
            MaintError::Api(e) => self.api_error(what, &e),
            MaintError::Transfer(TransferError::Io(e)) => io_error(what, &e),
            e @ (MaintError::TimedOut { .. }
            | MaintError::OutOfTime { .. }
            | MaintError::LeftOver { .. }) => {
                Error::new(ErrorCode::BackendRuntimeUnavailable, format!("{what}: {e}"))
            }
            e => Error::new(ErrorCode::BackendRuntimeRefused, format!("{what}: {e}")),
        }
    }

    /// The pairs of [`translate`] for one instance.
    fn pairs(&self, spec: &InstanceSpec) -> Vec<(String, String)> {
        let id = &spec.instance_id;
        let trees = &self.host.trees;
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let mut pairs = vec![
            (
                text(&self.settings.layout.instance_run_dir(id)),
                format!("{RUN_ROOT}/i/{id}"),
            ),
            (
                text(&self.settings.layout.hub_socket_dir(id)),
                format!("{RUN_ROOT}/h/{id}"),
            ),
            (
                text(&trees.run_i.join(id.as_str())),
                format!("{RUN_ROOT}/i/{id}"),
            ),
            (
                text(&trees.run_h.join(id.as_str())),
                format!("{RUN_ROOT}/h/{id}"),
            ),
            (
                text(&spec.space_data_path),
                Tree::Space(spec.space_id)
                    .path()
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                text(&spec.bundle_path),
                format!("{DATA_ROOT}/data/bundles/{}/{id}", spec.space_id),
            ),
        ];
        if let Some(key) = env_key(&spec.env_path) {
            pairs.push((text(&spec.env_path), format!("{DATA_ROOT}/data/envs/{key}")));
        }
        // The longest first, so that a path inside another is found.
        pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        pairs
    }

    /// The container's plan for an instance.
    #[allow(clippy::too_many_arguments)]
    fn instance_plan(
        &self,
        spec: &InstanceSpec,
        image: &str,
        image_env: ImageEnv,
        uid: u32,
        socket_dir: bool,
    ) -> ContainerPlan {
        let id = &spec.instance_id;
        let pairs = self.pairs(spec);
        let name = container_name(id);
        let run = format!("{RUN_ROOT}/i/{id}");
        let log = format!("{DATA_ROOT}/logs/{}", log_name(&name));
        let same = |path: String, writable: bool| Mount {
            source: path.clone().into(),
            target: path.into(),
            writable,
        };
        let mut mounts = vec![
            same(run.clone(), true),
            same(
                format!("{DATA_ROOT}/data/bundles/{}/{id}", spec.space_id),
                false,
            ),
            same(
                Tree::Space(spec.space_id)
                    .path()
                    .to_string_lossy()
                    .into_owned(),
                true,
            ),
            same(log.clone(), true),
        ];
        if socket_dir {
            mounts.push(same(format!("{RUN_ROOT}/h/{id}"), false));
        }
        if let Some(key) = env_key(&spec.env_path) {
            mounts.push(same(format!("{DATA_ROOT}/data/envs/{key}"), false));
        }
        let mut labels = BTreeMap::from([
            (HUB_LABEL.to_owned(), self.hub_label.clone()),
            (SPACE_LABEL.to_owned(), spec.space_id.to_string()),
            (INSTANCE_LABEL.to_owned(), id.to_string()),
            (VERSION_LABEL.to_owned(), spec.version_id.to_string()),
            (SPEC_HASH_LABEL.to_owned(), spec.metadata.spec_hash.clone()),
            (
                STARTED_LABEL.to_owned(),
                spec.metadata.started_at.to_string(),
            ),
        ]);
        if let Some(user) = &spec.metadata.user_id {
            labels.insert(USER_LABEL.to_owned(), user.to_string());
        }
        let mut shim_args: Vec<String> = [
            "exec",
            "--env",
            &format!("{run}/{}", rundir::ENV_FILE),
            "--log",
            &log,
            "--exit",
            &format!("{run}/{}", rundir::EXIT_FILE),
            "--",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        shim_args.extend(spec.command.iter().map(|w| translate(&pairs, w)));
        let limits = spec::Limits::from_spec(&spec.limits);
        ContainerPlan {
            role: Role::Instance,
            name,
            image_id: image.to_owned(),
            user: (uid, uid),
            work_dir: PathBuf::from(translate(&pairs, &spec.workdir.to_string_lossy())),
            image_env,
            mounts,
            tmp_bytes: tmp_bytes(limits.memory_bytes),
            limits,
            network: match spec.network {
                Network::Allow => Net::Pasta,
                Network::Deny => Net::None,
            },
            labels,
            shim_args,
            stop_timeout: STOP_TIMEOUT,
            capabilities: Vec::new(),
        }
    }

    /// The space's container-side id and host id, given to it now if it
    /// has none.
    async fn space_ids(&self, live: &Live, space: SpaceId) -> Result<(u32, u32)> {
        let uid = ids::allocate(&*self.records, space, self.settings.podman.space_uids).await?;
        let host = ids::host_id(&live.info.host.id_mappings.uidmap, uid).ok_or_else(|| {
            Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!("the runtime's id mapping does not hold the space's id {uid}"),
            )
        })?;
        Ok((uid, host))
    }

    /// The host id an instance's socket must belong to: the space's, from
    /// its container's labels and the records.
    async fn owner(&self, live: &Live, instance: &InstanceRef) -> Result<u32> {
        if let Some(uid) = lock(&self.lifetimes).owners.get(&instance.instance_id) {
            return Ok(*uid);
        }
        let name = container_name(&instance.instance_id);
        let found = match live.client.inspect(&name).await {
            Ok(found) => found,
            Err(ApiError::Status { code: 404, .. }) => return Err(unknown_instance(instance)),
            Err(e) => return Err(self.api_error("cannot look the instance up", &e)),
        };
        let space: SpaceId = found
            .config
            .labels
            .get(SPACE_LABEL)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| unknown_instance(instance))?;
        let uid = self
            .records
            .container_uid(space)
            .await?
            .ok_or_else(|| unknown_instance(instance))?;
        let host = ids::host_id(&live.info.host.id_mappings.uidmap, uid)
            .ok_or_else(|| unknown_instance(instance))?;
        lock(&self.lifetimes)
            .owners
            .insert(instance.instance_id.clone(), host);
        Ok(host)
    }

    /// The peer of the runtime's socket now.
    async fn peer_now(&self, runtime_uid: u32) -> Option<(i32, Option<u64>)> {
        let socket = &self.settings.podman.socket;
        let dir = socket_dir(socket);
        let name = socket.file_name()?.to_str()?;
        let stream = connect::connect(dir, name, Owner::Uid(runtime_uid))
            .await
            .ok()?;
        let cred = rustix::net::sockopt::socket_peercred(&stream).ok()?;
        let pid = cred.pid.as_raw_nonzero().get();
        let start = lifetime::read_process(&self.host.proc_root, i64::from(pid), None)
            .map(|seen| seen.start_time);
        Some((pid, start))
    }

    /// Compares the peer with the one recorded: another process, or the
    /// same pid with another start time, is a restart of the user manager
    /// (C79): every instance is marked for replacement, each confirmed gone
    /// by C97 before it is replaced, and a warning is shown until the next
    /// establishment.
    async fn compare_peer(&self, client: &Client, now: (i32, Option<u64>)) {
        let before = lock(&self.state).peer;
        let changed = match before {
            Some((pid, start)) => {
                pid != now.0 || (start.is_some() && now.1.is_some() && start != now.1)
            }
            None => false,
        };
        lock(&self.state).peer = Some(now);
        if !changed {
            return;
        }
        let warning = format!(
            "the runtime user's manager restarted (the socket's peer is another process than \
             before): every container it held is gone with it. Each instance is replaced once \
             its scope is confirmed empty. If Podman does not answer, root runs what `{RECOVER}` \
             prints"
        );
        tracing::warn!(backend = %self.name(), "{warning}");
        let names: Vec<String> = match client.list(HUB_LABEL, &self.hub_label).await {
            Ok(listed) => listed
                .iter()
                .filter(|c| c.labels.get(ROLE_LABEL).map(String::as_str) == Some("instance"))
                .filter_map(|c| {
                    c.names
                        .first()
                        .map(|n| n.trim_start_matches('/').to_owned())
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        lock(&self.lifetimes).replace.extend(names);
        lock(&self.state).peer_changed = Some(warning);
    }

    /// The image maintenance and the probes run in: the first of the
    /// configured images that Podman holds and that may be used.
    async fn maint_image(&self, client: &Client) -> std::result::Result<MaintImage, Refusal> {
        let mut why = Vec::new();
        for image in &self.settings.images {
            match client.image_inspect(&image.reference).await {
                Ok(found) => match api::check_image(&found) {
                    Ok(()) => {
                        return Ok(MaintImage {
                            id: found.id.clone(),
                            env: image_env(&found.config.env),
                        });
                    }
                    Err(e) => why.push(format!("{}: {e}", image.name)),
                },
                Err(e @ (ApiError::Unavailable(_) | ApiError::Timeout { .. })) => {
                    return Err(Refusal::Unavailable(e.to_string()));
                }
                Err(e) => why.push(format!("{}: {e}", image.name)),
            }
        }
        Err(Refusal::Refused(if why.is_empty() {
            "no [[images]] entry is configured: the kind runs its maintenance and its probes in \
             the first configured image"
                .to_owned()
        } else {
            format!(
                "no configured image can be used ({}); build or load one as the runtime user",
                why.join("; ")
            )
        }))
    }

    /// Sets every protection pending with `error`'s reason, and keeps the
    /// error for what asks later.
    fn not_established(&self, error: &Error) {
        let mut state = lock(&self.state);
        state.protections = establish::pending(&format!(
            "the backend could not be established: {}",
            error.message
        ));
        state.attempts = None;
        state.refused = Some(error.clone());
        *lock(&self.live) = None;
    }

    async fn establish_inner(&self) -> Result<Capabilities> {
        let _one = self.establishing.lock().await;
        let refusal = |r: Refusal| r.to_error(&self.settings.name);
        let checked = check::run(&self.host, &self.settings.podman)
            .await
            .map_err(refusal)?;
        let kind_version = format!(
            "{KIND} {}; setup {}",
            checked.info.version.version, checked.setup_version
        );
        // The peer: a restart since the last look marks every instance.
        self.compare_peer(&checked.client, checked.peer).await;
        // C125(2): every stored id inside the ranges.
        match self.records.container_uids().await {
            Ok(stored) => check_stored_uids(
                &stored,
                self.settings.podman.space_uids,
                self.settings.podman.build_uids,
            )
            .map_err(|why| refusal(Refusal::Refused(why)))?,
            Err(e) if crate::error::Error::of(&e) == Some(crate::error::Error::Unsupported) => {}
            Err(e) => return Err(e),
        }
        let image = self.maint_image(&checked.client).await.map_err(refusal)?;
        let runtime_uid = checked.runtime.0;
        let probe_id = ids::probe_id(
            self.settings.podman.space_uids,
            self.settings.podman.build_uids,
        )
        .ok_or_else(|| {
            refusal(Refusal::Refused(
                "space_uids and build_uids leave no id from 1000 below 65534 for the probes".into(),
            ))
        })?;
        let addresses = (self.host.addresses)().unwrap_or_default();
        let probing = Probing {
            client: &checked.client,
            info: &checked.info,
            image: &image,
            hub_label: &self.hub_label,
            trees: &self.host.trees,
            runtime_uid,
            hub_uid: self.host.hub.0,
            probe_id,
            setup: true,
            addresses,
            hidden: vec![
                self.settings.layout.data_dir().to_path_buf(),
                self.settings.podman.socket.clone(),
            ],
            route: self.host.route.clone(),
        };
        let undecided = |u: Undecided| match u {
            Undecided::Unavailable(why) => refusal(Refusal::Unavailable(why)),
            Undecided::Refused(why) => refusal(Refusal::Refused(why)),
            Undecided::Failed(why) => Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!(
                    "the backend `{}` could not establish its protections: {why}",
                    self.name()
                ),
            ),
        };
        let adopted = lock(&self.state).adopted.take().filter(|last| {
            last.kind_version == kind_version && last.hub_version == openseat_types::VERSION
        });
        // The record taken: no probe container is started (C83).
        let service = if adopted.is_some() {
            establish::service_limits_unstarted(&probing).await
        } else {
            establish::service_limits(&probing).await
        }
        .map_err(undecided)?;
        let (protections, attempts, allow_refused) = match adopted {
            Some(last) => {
                let allow = last
                    .capabilities
                    .note
                    .as_deref()
                    .and_then(|note| note.lines().find(|l| l.contains(ALLOW_REFUSED)))
                    .map(str::to_owned);
                (last.capabilities.protections, None, allow)
            }
            None => {
                let found = establish::establish(&probing, service)
                    .await
                    .map_err(undecided)?;
                (found.reports, Some(found.attempts), found.allow_refused)
            }
        };
        let transfer = Transfer::open(&self.host.trees, runtime_uid).map_err(|e| {
            refusal(Refusal::Refused(format!(
                "{}: {e}",
                self.host.trees.transfer.display()
            )))
        })?;
        let maint = Maint::new(
            checked.client.clone(),
            Runtime {
                info: checked.info.clone(),
                service,
                setup: true,
            },
            image,
            self.hub_label.clone(),
            MaintLimits::default(),
            transfer,
            self.host.trees.run_i.clone(),
        );
        let started = trees::start(&maint)
            .await
            .map_err(|e| self.maint_error("the kind's start", e))?;
        if !started.containers.kept.is_empty() || started.categories.is_some() {
            tracing::warn!(backend = %self.name(), "at the kind's start: {started:?}");
        }
        let live = Arc::new(Live {
            client: checked.client.clone(),
            info: checked.info.clone(),
            runtime: checked.runtime,
            maint,
            service,
            setup: true,
        });
        {
            let mut state = lock(&self.state);
            state.protections = protections;
            state.attempts = attempts;
            state.kind_version = kind_version;
            state.warnings = checked.warnings.clone();
            state.allow_refused = allow_refused;
            state.refused = None;
            state.peer_changed = None;
        }
        *lock(&self.live) = Some(live);
        self.watch_logs();
        Ok(Backend::capabilities(self))
    }

    /// The log watcher (C96), started once.
    fn watch_logs(&self) {
        let mut watcher = lock(&self.watcher);
        if watcher.is_some() {
            return;
        }
        let logs = self.host.trees.logs.clone();
        *watcher = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(LOG_WATCH).await;
                let logs = logs.clone();
                let _ = tokio::task::spawn_blocking(move || rotate_logs(&logs)).await;
            }
        }));
    }

    /// Removes what start made for an instance that did not start: its
    /// container, environment file, runtime directory and bundle copy.
    async fn undo_start(&self, live: &Live, spec: &InstanceSpec, made: Option<&str>) {
        if let Some(id) = made {
            let _ = live.client.delete(id).await;
        }
        let run = self.host.trees.run_i.join(spec.instance_id.as_str());
        rundir::remove_env(&run);
        self.remove_run_dir(live, spec.instance_id.as_str()).await;
        let _ = live
            .maint
            .run_ok(
                &MaintOp::Remove {
                    name: spec.instance_id.to_string(),
                },
                &Tree::Bundles(spec.space_id),
                None,
                trees::SHORT_LIMIT,
            )
            .await;
    }

    /// Removes a runtime directory; one the workload closed to the Hub is
    /// emptied by maintenance first.
    async fn remove_run_dir(&self, live: &Live, id: &str) {
        let run_i = &self.host.trees.run_i;
        if rundir::remove(run_i, id).is_err() && trees::empty_run_dir(&live.maint, id).await.is_ok()
        {
            let _ = rundir::remove(run_i, id);
        }
    }

    async fn start_inner(&self, live: &Live, spec: &InstanceSpec) -> Result<InstanceRef> {
        let instance = InstanceRef::new(spec.instance_id.clone());
        if spec.command.is_empty() {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "the launch command is empty; the content type or the space's `[launch]` must \
                 give one",
            ));
        }
        let Some(image) = spec.image.clone() else {
            return Err(crate::error::unsupported_here(
                "an instance on a `podman` backend runs in an image, and the deployment named \
                 none",
            ));
        };
        // C92: an allowed network only where the rules deny what it must
        // not reach.
        if spec.network == Network::Allow {
            if let Some(why) = lock(&self.state).allow_refused.clone() {
                return Err(Error::new(ErrorCode::BackendRuntimeRefused, why));
            }
            let addresses = (self.host.addresses)().map_err(|why| {
                Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!("the host's addresses cannot be read: {why}"),
                )
            })?;
            netrules::check_before_allowed_start(&self.host.show, live.runtime.0, &addresses)
                .await
                .map_err(|why| {
                    Error::new(
                        ErrorCode::BackendRuntimeRefused,
                        format!("an instance with an allowed network is not started: {why}"),
                    )
                })?;
        }
        let found_image = live
            .client
            .image_inspect(&image)
            .await
            .map_err(|e| match e {
                ApiError::Status { code: 404, .. } => Error::new(
                    ErrorCode::BackendImageMissing,
                    format!("the image {image} is not in the runtime user's storage"),
                ),
                e => self.api_error("cannot inspect the instance's image", &e),
            })?;
        api::check_image(&found_image).map_err(|e| self.api_error("the instance's image", &e))?;
        let (uid, host) = self.space_ids(live, spec.space_id).await?;
        trees::prepare_space(&live.maint, spec.space_id, uid)
            .await
            .map_err(|e| self.maint_error("the space's data directory", e))?;
        // Its own copy of the bundle, the runtime user's and read-only.
        trees::prepare_bundles(&live.maint, spec.space_id)
            .await
            .map_err(|e| self.maint_error("the space's bundles", e))?;
        let id = spec.instance_id.to_string();
        live.maint
            .run_ok(
                &MaintOp::Mkdir {
                    name: id.clone(),
                    uid: RUNTIME_ID,
                    gid: RUNTIME_ID,
                    mode: 0o755,
                },
                &Tree::Bundles(spec.space_id),
                None,
                trees::SHORT_LIMIT,
            )
            .await
            .map_err(|e| self.maint_error("the instance's bundle", e))?;
        if let Err(e) = live
            .maint
            .cross_in(
                &spec.bundle_path,
                &Tree::Bundle(spec.space_id, id.clone()),
                (RUNTIME_ID, RUNTIME_ID),
                self.settings.bundle_limits,
                BUNDLE_LIMIT,
            )
            .await
        {
            self.undo_start(live, spec, None).await;
            return Err(self.maint_error("the instance's bundle", e));
        }
        // The runtime directory, the environment file and the log.
        let pairs = self.pairs(spec);
        let made = (|| -> std::io::Result<()> {
            let dir = rundir::make_run_dir(
                &self.host.trees.run_i,
                &id,
                live.runtime.0,
                host,
                self.host.hub.0,
            )?;
            let env: BTreeMap<String, String> = spec
                .env
                .iter()
                .map(|(k, v)| (k.clone(), translate(&pairs, v)))
                .collect();
            rundir::write_env(dir.as_fd(), &env, host)?;
            let name = container_name(&spec.instance_id);
            let log = self.host.trees.logs.join(log_name(&name));
            establish::make_log(&log)?;
            let link = logs::instance_log(&self.settings.layout, &spec.instance_id);
            if let Some(parent) = link.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&log, &link)?;
            Ok(())
        })();
        if let Err(e) = made {
            self.undo_start(live, spec, None).await;
            return Err(io_error("cannot make the instance's runtime directory", &e));
        }
        // The Hub's socket, bound by the Hub before the start.
        let socket_dir = self.host.trees.run_h.join(&id);
        let has_socket_dir = socket_dir.is_dir();
        if socket_dir.join(HUB_SOCKET_NAME).exists()
            && let Err(e) = rundir::open_socket_to(&socket_dir, HUB_SOCKET_NAME, host)
        {
            self.undo_start(live, spec, None).await;
            return Err(io_error("cannot give the Hub socket to the space", &e));
        }
        let image_env = image_env(&found_image.config.env);
        let plan = self.instance_plan(spec, &found_image.id, image_env, uid, has_socket_dir);
        let created = match live.client.create(&plan).await {
            Ok(created) => created,
            Err(e) => {
                let left = matches!(e, ApiError::LeftOver { .. }).then_some(plan.name.as_str());
                self.undo_start(live, spec, left).await;
                return Err(self.api_error("the instance's container was not made", &e));
            }
        };
        let compared = async {
            live.client
                .init(&created.id)
                .await
                .map_err(|e| self.api_error("the instance's container was not initialised", &e))?;
            let found =
                live.client.inspect(&created.id).await.map_err(|e| {
                    self.api_error("the instance's container cannot be inspected", &e)
                })?;
            let differences =
                drift::differences(&found, &live.info, &plan, &live.service, live.setup);
            if !differences.is_empty() {
                let shown: Vec<String> = differences.iter().map(ToString::to_string).collect();
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!(
                        "the runtime made the instance's container other than asked, and it was \
                         deleted before it started: {}",
                        shown.join("; ")
                    ),
                ));
            }
            live.client
                .start(&created.id)
                .await
                .map_err(|e| self.api_error("the instance's container was not started", &e))
        }
        .await;
        if let Err(e) = compared {
            self.undo_start(live, spec, Some(&created.id)).await;
            return Err(e);
        }
        lock(&self.lifetimes)
            .owners
            .insert(spec.instance_id.clone(), host);
        Ok(instance)
    }

    /// The status of an instance whose container `found` is, by C97.
    async fn judge(
        &self,
        live: &Live,
        instance: &InstanceRef,
        found: &ContainerInspect,
    ) -> Result<Status> {
        let name = container_name(&instance.instance_id);
        let state = &found.state;
        match state.status.as_deref() {
            Some("exited" | "stopped") => return Ok(self.ended(live, instance, found).await),
            Some("created" | "configured" | "initialized") => return Ok(Status::Starting),
            _ => {}
        }
        if state.running != Some(true) {
            return Err(Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                format!(
                    "Podman reports the instance's container in the state {:?}: nothing is \
                     decided until it says more",
                    state.status
                ),
            ));
        }
        let marked = lock(&self.lifetimes).replace.contains(&name);
        let first = lock(&self.lifetimes).conmon.get(&name).copied();
        let (conmon, seen) = match state.conmon_pid {
            Some(pid) => lifetime::conmon(&self.host.proc_root, pid, live.runtime.0, first),
            None => (Conmon::Unknown, None),
        };
        if let Some(start) = seen {
            lock(&self.lifetimes)
                .conmon
                .entry(name.clone())
                .or_insert(start);
        }
        if marked || conmon == Conmon::Gone {
            // Deleted with force; lost once its scope is empty.
            match live.client.delete(&found.id).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                Err(e) => {
                    return Err(self.api_error("the instance's container could not be deleted", &e));
                }
            }
            {
                let mut lifetimes = lock(&self.lifetimes);
                lifetimes.ending.insert(name.clone(), found.id.clone());
                lifetimes.conmon.remove(&name);
            }
            return self.ending(live, instance, &name, &found.id);
        }
        let socket = self
            .host
            .trees
            .run_i
            .join(instance.instance_id.as_str())
            .join(SOCKET_NAME);
        Ok(if socket.exists() {
            Status::Running
        } else {
            Status::Starting
        })
    }

    /// An instance whose container was deleted with force: lost once the
    /// scope is empty or gone, unknown until then.
    fn ending(&self, live: &Live, instance: &InstanceRef, name: &str, id: &str) -> Result<Status> {
        let events = lifetime::scope_events(&self.host.cgroup_root, live.runtime.0, id);
        match lifetime::scope_populated(&events) {
            Some(false) => {
                let mut lifetimes = lock(&self.lifetimes);
                lifetimes.ending.remove(name);
                lifetimes.replace.remove(name);
                Ok(Status::Exited {
                    code: None,
                    reason: ExitReason::Lost,
                })
            }
            _ => Err(crate::error::busy(
                "instance",
                format!(
                    "the container of instance `{instance}` was deleted with force since its \
                     conmon is gone, and a process of it may still run (its scope is not \
                     empty): it is counted lost only once its scope is empty"
                ),
            )),
        }
    }

    /// How an exited container ended: Podman's status and its word on a
    /// kill for memory; the exit record only as a claim of the space, kept
    /// where it agrees with Podman (a signal whose number Podman's status
    /// carries).
    async fn ended(&self, live: &Live, instance: &InstanceRef, found: &ContainerInspect) -> Status {
        let code = found.state.exit_code;
        let claims = match self.owner(live, instance).await {
            Ok(owner) => {
                let dir = self.host.trees.run_i.join(instance.instance_id.as_str());
                std::fs::File::open(&dir)
                    .ok()
                    .and_then(|d| maint::claims(d.as_fd(), rundir::EXIT_FILE, owner))
            }
            Err(_) => None,
        };
        let ended = maint::describe_end(code, found.state.oom_killed, claims, false);
        let reason = if ended.oom_killed == Some(true) {
            ExitReason::OomKilled
        } else if let Some(signal) = ended.claims.and_then(|c| c.signal)
            && code == Some(128 + signal)
        {
            ExitReason::Signalled(signal)
        } else {
            ExitReason::Exited
        };
        Status::Exited { code, reason }
    }

    async fn status_inner(&self, live: &Live, instance: &InstanceRef) -> Result<Status> {
        let name = container_name(&instance.instance_id);
        let ending = lock(&self.lifetimes).ending.get(&name).cloned();
        if let Some(id) = ending {
            return self.ending(live, instance, &name, &id);
        }
        match live.client.inspect(&name).await {
            Ok(found) => self.judge(live, instance, &found).await,
            Err(ApiError::Status { code: 404, .. }) => {
                let run = self.host.trees.run_i.join(instance.instance_id.as_str());
                if std::fs::symlink_metadata(&run).is_ok() {
                    // Podman does not know it: gone.
                    Ok(Status::Exited {
                        code: None,
                        reason: ExitReason::Lost,
                    })
                } else {
                    Err(unknown_instance(instance))
                }
            }
            // An API that does not answer is never loss (C97).
            Err(e) => Err(self.api_error("the instance's state is not known", &e)),
        }
    }

    /// The metadata of a listed container, from its labels.
    fn metadata(labels: &BTreeMap<String, String>) -> Option<InstanceMetadata> {
        Some(InstanceMetadata {
            instance_id: labels.get(INSTANCE_LABEL)?.parse().ok()?,
            space_id: labels.get(SPACE_LABEL)?.parse().ok()?,
            version_id: labels.get(VERSION_LABEL)?.parse().ok()?,
            spec_hash: labels.get(SPEC_HASH_LABEL)?.clone(),
            started_at: labels.get(STARTED_LABEL)?.parse().ok()?,
            user_id: match labels.get(USER_LABEL) {
                Some(user) => Some(user.parse().ok()?),
                None => None,
            },
        })
    }

    async fn stop_inner(&self, live: &Live, instance: &InstanceRef, grace: Duration) -> Result<()> {
        let name = container_name(&instance.instance_id);
        let space = match live.client.inspect(&name).await {
            Ok(found) => found
                .config
                .labels
                .get(SPACE_LABEL)
                .and_then(|s| s.parse::<SpaceId>().ok()),
            Err(ApiError::Status { code: 404, .. }) => None,
            Err(e) => return Err(self.api_error("the instance cannot be looked up", &e)),
        };
        match live.client.stop(&name, grace).await {
            Ok(())
            | Err(ApiError::Status {
                code: 404 | 304, ..
            }) => {}
            Err(e) => return Err(self.api_error("the instance was not stopped", &e)),
        }
        match live.client.delete(&name).await {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
            Err(e) => return Err(self.api_error("the instance's container was not deleted", &e)),
        }
        {
            let mut lifetimes = lock(&self.lifetimes);
            lifetimes.conmon.remove(&name);
            lifetimes.replace.remove(&name);
            lifetimes.ending.remove(&name);
            lifetimes.owners.remove(&instance.instance_id);
        }
        let id = instance.instance_id.to_string();
        self.remove_run_dir(live, &id).await;
        if let Some(space) = space {
            live.maint
                .run_ok(
                    &MaintOp::Remove { name: id },
                    &Tree::Bundles(space),
                    None,
                    trees::SHORT_LIMIT,
                )
                .await
                .map_err(|e| self.maint_error("the instance's bundle", e))?;
        }
        Backend::remove_hub_socket_dir(self, &instance.instance_id).await
    }

    /// C132(3): everything of the space, found by its label and by the
    /// space's host id, then its trees by ownership.
    async fn remove_space_inner(&self, live: &Live, space: SpaceId) -> Result<()> {
        let uid = match self.records.container_uid(space).await {
            Ok(Some(uid)) => uid,
            // No id: nothing of the space was ever made here.
            Ok(None) => return Ok(()),
            Err(e) if e.code == ErrorCode::RequestNotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let host = ids::host_id(&live.info.host.id_mappings.uidmap, uid).ok_or_else(|| {
            Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!("the runtime's id mapping does not hold the space's id {uid}"),
            )
        })?;
        // Its containers, by the space's label, this Hub's only.
        let listed = live
            .client
            .list(SPACE_LABEL, &space.to_string())
            .await
            .map_err(|e| self.api_error("the space's containers cannot be listed", &e))?;
        for container in listed
            .iter()
            .filter(|c| c.labels.get(HUB_LABEL) == Some(&self.hub_label))
        {
            match live.client.delete(&container.id).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                Err(e) => {
                    return Err(self.api_error("a container of the space was not deleted", &e));
                }
            }
        }
        // The runtime and socket directories that give the space's host id
        // an entry.
        let run_dirs = given_to(&self.host.trees.run_i, host)
            .map_err(|e| io_error("cannot read the runtime directories", &e))?;
        for dir in given_to(&self.host.trees.run_h, host)
            .map_err(|e| io_error("cannot read the Hub socket directories", &e))?
        {
            rundir::remove(&self.host.trees.run_h, &dir)
                .map_err(|e| io_error("cannot remove a Hub socket directory of the space", &e))?;
        }
        trees::remove_space_owned(&live.maint, space, uid, &run_dirs, REMOVE_SPACE_LIMIT)
            .await
            .map_err(|e| self.maint_error("the space's trees", e))?;
        for dir in &run_dirs {
            rundir::remove(&self.host.trees.run_i, dir)
                .map_err(|e| io_error("cannot remove a runtime directory of the space", &e))?;
        }
        Ok(())
    }

    async fn housekeeping_inner(&self, live: &Live) -> Result<()> {
        let mut first: Option<Error> = None;
        if let Err(e) = trees::housekeeping(&live.maint).await {
            first.get_or_insert(self.maint_error("the maintenance's housekeeping", e));
        }
        if let Some(now) = self.peer_now(live.runtime.0).await {
            self.compare_peer(&live.client, now).await;
        }
        let listed = match live.client.list(HUB_LABEL, &self.hub_label).await {
            Ok(listed) => listed,
            Err(e) => return Err(first.unwrap_or_else(|| self.api_error("cannot list", &e))),
        };
        let starting = lock(&self.lifetimes).starting.clone();
        let mut names = BTreeSet::new();
        for container in &listed {
            let name = container
                .names
                .first()
                .map(|n| n.trim_start_matches('/').to_owned())
                .unwrap_or_default();
            names.insert(name.clone());
            let instance = container.labels.get(ROLE_LABEL).map(String::as_str) == Some("instance");
            let never_started = matches!(
                container.state.as_deref(),
                Some("created" | "configured" | "initialized")
            );
            // Containers that never started and that no start is making.
            if instance && never_started && !starting.contains(&name) {
                if let Err(e) = live.client.delete(&container.id).await {
                    first.get_or_insert(self.api_error("a container left by a start", &e));
                }
                names.remove(&name);
            }
        }
        // Runtime directories of instances no container is left of.
        let run_i = &self.host.trees.run_i;
        for dir in crate::hub_dir::list(run_i).unwrap_or_default() {
            let Ok(id) = dir.parse::<InstanceId>() else {
                continue;
            };
            let name = container_name(&id);
            if !names.contains(&name) && !starting.contains(&name) {
                self.remove_run_dir(live, &dir).await;
            }
        }
        // Log files no container and no link of the Hub's names.
        for file in crate::hub_dir::list(&self.host.trees.logs).unwrap_or_default() {
            let Some(id) = file
                .strip_prefix("openseat-")
                .and_then(|rest| rest.split(".log").next())
                .and_then(|id| id.parse::<InstanceId>().ok())
            else {
                continue;
            };
            let link = logs::instance_log(&self.settings.layout, &id);
            let name = container_name(&id);
            if !names.contains(&name)
                && !starting.contains(&name)
                && std::fs::symlink_metadata(&link).is_err()
            {
                let _ = std::fs::remove_file(self.host.trees.logs.join(&file));
            }
        }
        match first {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// The key of an environment, from the Hub's path of it (its last part).
fn env_key(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let key = path.file_name()?.to_str()?;
    maint::is_name(key).then(|| key.to_owned())
}

/// The entries of `root` whose access-control list names `host`.
fn given_to(root: &Path, host: u32) -> std::io::Result<Vec<String>> {
    let mut found = Vec::new();
    for name in crate::hub_dir::list(root)? {
        let Ok(list) = rundir::read_acl(&root.join(&name), "system.posix_acl_access") else {
            continue;
        };
        if rundir::named_users(&list).is_some_and(|users| users.iter().any(|(id, _)| *id == host)) {
            found.push(name);
        }
    }
    Ok(found)
}

/// One pass of the log watcher over `logs`: each container's log file.
pub fn rotate_logs(logs: &Path) {
    for name in crate::hub_dir::list(logs).unwrap_or_default() {
        if name.ends_with(".log") {
            let _ = logs::rotate_tail(&logs.join(name), LOG_MAX_BYTES, LOG_KEEP);
        }
    }
}

impl Backend for PodmanBackend {
    fn capabilities(&self) -> Capabilities {
        let state = lock(&self.state);
        let mut caps = Capabilities::uniform(KIND, &Established::pending("not established yet"));
        caps.protections = state.protections.clone();
        caps.location = Location::Node;
        caps.listen_modes = vec![ListenMode::Unix];
        caps.storage = Storage::Path;
        caps.output = Output::File;
        caps.file_work = FileWork::Workload;
        caps.platforms = self
            .settings
            .images
            .iter()
            .map(|i| i.name.clone())
            .collect();
        caps.testing_only = false;
        let open: Vec<&str> = caps
            .protections
            .iter()
            .filter(|r| {
                matches!(
                    r.instances,
                    Established::Missing { .. } | Established::Partial { .. }
                )
            })
            .map(|r| r.protection.as_str())
            .collect();
        if !open.is_empty() {
            caps.warning = Some(format!(
                "the probes found {} missing on this host; `openseat-hub check` names each \
                 attempt",
                open.join(", ")
            ));
        }
        let mut note: Vec<String> = state.warnings.clone();
        note.extend(state.peer_changed.clone());
        note.extend(state.allow_refused.clone());
        caps.note = (!note.is_empty()).then(|| note.join("\n"));
        caps
    }

    async fn prepare(&self, _spec: EnvironmentSpec, _log: LogSink) -> Result<EnvironmentRef> {
        Err(crate::error::unsupported_here(
            "environments are built on a `podman` backend from piece 4.3-G on",
        ))
    }

    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        let live = self.live()?;
        let name = container_name(&spec.instance_id);
        lock(&self.lifetimes).starting.insert(name.clone());
        let started = self.start_inner(&live, &spec).await;
        lock(&self.lifetimes).starting.remove(&name);
        started
    }

    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        let live = self.live()?;
        self.stop_inner(&live, instance, grace).await
    }

    async fn list(&self) -> Result<Vec<ListedInstance>> {
        let live = self.live()?;
        let listed = live
            .client
            .list(HUB_LABEL, &self.hub_label)
            .await
            .map_err(|e| self.api_error("the instances cannot be listed", &e))?;
        let mut out = Vec::new();
        for container in listed
            .iter()
            .filter(|c| c.labels.get(ROLE_LABEL).map(String::as_str) == Some("instance"))
        {
            let metadata = Self::metadata(&container.labels);
            let Some(id) = container
                .labels
                .get(INSTANCE_LABEL)
                .and_then(|i| i.parse::<InstanceId>().ok())
            else {
                continue;
            };
            let instance = InstanceRef::new(id);
            let status = match self.status_inner(&live, &instance).await {
                Ok(status) => status,
                // Not decided: kept, as one that is not ready.
                Err(e)
                    if crate::error::Error::of(&e)
                        .is_some_and(|k| matches!(k, crate::error::Error::Busy(_))) =>
                {
                    Status::Starting
                }
                Err(e) if e.code == ErrorCode::InstanceLost => continue,
                Err(e) => return Err(e),
            };
            out.push(ListedInstance {
                instance,
                metadata,
                status,
            });
        }
        out.sort_by(|a, b| a.instance.instance_id.cmp(&b.instance.instance_id));
        Ok(out)
    }

    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        let live = self.live()?;
        self.status_inner(&live, instance).await
    }

    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        let live = match self.live() {
            Ok(live) => live,
            Err(e) => return ProbeResult::Failed(e.message),
        };
        let owner = match self.owner(&live, instance).await {
            Ok(owner) => owner,
            Err(e) => {
                return ProbeResult::Failed(format!(
                    "cannot connect to the instance: {}",
                    e.message
                ));
            }
        };
        let dir = self.host.trees.run_i.join(instance.instance_id.as_str());
        crate::probe::probe_socket(&dir, SOCKET_NAME, Owner::Uid(owner), check).await
    }

    async fn connect(&self, instance: &InstanceRef) -> Result<UnixStream> {
        let live = self.live()?;
        let dir = self.host.trees.run_i.join(instance.instance_id.as_str());
        if !dir.exists() {
            return Err(unknown_instance(instance));
        }
        let owner = self.owner(&live, instance).await?;
        connect::connect(&dir, SOCKET_NAME, Owner::Uid(owner))
            .await
            .map_err(|e| {
                Error::new(
                    ErrorCode::InstanceLost,
                    format!("cannot connect to instance `{instance}`: {e}"),
                )
            })
    }

    async fn logs(
        &self,
        instance: &InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> Result<LogStream> {
        let link = logs::instance_log(&self.settings.layout, &instance.instance_id);
        if std::fs::symlink_metadata(&link).is_err()
            && !self
                .host
                .trees
                .run_i
                .join(instance.instance_id.as_str())
                .exists()
        {
            return Err(unknown_instance(instance));
        }
        Ok(logs::read(link, from_offset, follow))
    }

    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        let live = self.live()?;
        let (uid, _) = self.space_ids(&live, space).await?;
        trees::prepare_space(&live.maint, space, uid)
            .await
            .map_err(|e| self.maint_error("the space's data directory", e))
    }

    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        let live = self.live()?;
        self.remove_space_inner(&live, space).await
    }

    async fn start_run(&self, _spec: RunSpec) -> Result<RunRef> {
        Err(crate::error::unsupported_here(
            "runs on a `podman` backend come in piece 4.3-H",
        ))
    }

    async fn run_status(&self, _run: &RunRef) -> Result<RunStatus> {
        Err(crate::error::unsupported_here(
            "runs on a `podman` backend come in piece 4.3-H",
        ))
    }

    async fn run_was_started(&self, _run: &RunRef) -> Option<bool> {
        None
    }

    async fn stop_run(&self, _run: &RunRef, _grace: Duration) -> Result<()> {
        Err(crate::error::unsupported_here(
            "runs on a `podman` backend come in piece 4.3-H",
        ))
    }

    async fn finish_run(&self, _run: &RunRef, _keep_output: bool) -> Result<RunFinished> {
        Err(crate::error::unsupported_here(
            "runs on a `podman` backend come in piece 4.3-H",
        ))
    }

    async fn remove_run(&self, _run: &RunRef) -> Result<()> {
        Err(crate::error::unsupported_here(
            "runs on a `podman` backend come in piece 4.3-H",
        ))
    }

    async fn hub_socket_dir(
        &self,
        space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        let live = self.live()?;
        let (_, host) = self.space_ids(&live, space).await?;
        rundir::make_socket_dir(
            &self.host.trees.run_h,
            instance.as_str(),
            live.runtime.0,
            host,
        )
        .map_err(|e| io_error("cannot create the unit's Hub socket directory", &e))?;
        Ok(HubSocketPlace {
            dir: self.host.trees.run_h.join(instance.as_str()),
            peer_uid: host,
        })
    }

    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        rundir::remove(&self.host.trees.run_h, instance.as_str())
            .map_err(|e| io_error("cannot remove the unit's Hub socket directory", &e))
    }

    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        Ok(crate::hub_dir::list(&self.host.trees.run_h)
            .map_err(|e| io_error("cannot read the Hub socket directories", &e))?
            .into_iter()
            .filter_map(|name| name.parse().ok())
            .collect())
    }

    async fn space_data_empty(&self, _space: SpaceId) -> Result<bool> {
        Err(crate::error::unsupported("space_data_empty"))
    }

    async fn hand_over_space(&self, _space: SpaceId) -> Result<()> {
        Err(crate::error::unsupported("hand_over_space"))
    }

    async fn take_space(&self, _space: SpaceId) -> Result<PathBuf> {
        Err(crate::error::unsupported("take_space"))
    }

    async fn establish(&self) -> Result<Capabilities> {
        let established = self.establish_inner().await;
        if let Err(e) = &established {
            self.not_established(e);
        }
        established
    }

    /// One pass at a time; a pass while one runs does nothing.
    async fn housekeeping(&self) -> Result<()> {
        let Ok(_one) = self.housekeeping.try_lock() else {
            return Ok(());
        };
        let Ok(live) = self.live() else {
            return Ok(());
        };
        self.housekeeping_inner(&live).await
    }

    fn kind_version(&self) -> String {
        lock(&self.state).kind_version.clone()
    }

    /// The cheap checks, then the record compared (C83): the same Hub
    /// version and `kind_version` ("podman <version>; setup <version>")
    /// takes the record's protections at the next `establish`, and no
    /// protection's probe runs. Anything else, a check that does not pass
    /// included, probes.
    async fn establish_needed(&self, last: Option<LastEstablished>) -> bool {
        let Some(last) = last else {
            return true;
        };
        if last.hub_version != openseat_types::VERSION || last.capabilities.kind != KIND {
            return true;
        }
        let Ok(checked) = check::run(&self.host, &self.settings.podman).await else {
            return true;
        };
        let now = format!(
            "{KIND} {}; setup {}",
            checked.info.version.version, checked.setup_version
        );
        if now != last.kind_version {
            return true;
        }
        lock(&self.state).adopted = Some(last);
        false
    }

    fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        lock(&self.state).attempts.clone()
    }

    /// The images are examined from piece 4.3-G on.
    async fn images(&self) -> Result<Vec<FoundImage>> {
        Ok(Vec::new())
    }
}

impl crate::backend::Environments for PodmanBackend {
    fn plan(
        &self,
        _plan: &openseat_types::plan::EnvironmentPlan,
        _bundle_dir: &Path,
        _space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        Err(crate::error::unsupported_here(
            "a `podman` backend plans environments on an image, from piece 4.3-G on",
        ))
    }

    fn plan_with_steps(
        &self,
        _plan: &openseat_types::plan::EnvironmentPlan,
        _bundle_dir: &Path,
        _space: SpaceId,
        _steps: &[openseat_types::plan::PlanStep],
        _bundle: &str,
    ) -> Result<EnvironmentSpec> {
        Err(crate::error::unsupported_here(
            "a `podman` backend plans environments on an image, from piece 4.3-G on",
        ))
    }

    fn plan_on_image(
        &self,
        _plan: &openseat_types::plan::EnvironmentPlan,
        _bundle_dir: &Path,
        _space: SpaceId,
        _steps: &[openseat_types::plan::PlanStep],
        _bundle: &str,
        _image: &crate::backend::ImageUse,
    ) -> Result<EnvironmentSpec> {
        Err(crate::error::unsupported_here(
            "environments are built on a `podman` backend from piece 4.3-G on",
        ))
    }

    fn platform_changed(&self, _key: &str) -> Option<bool> {
        None
    }

    fn remove(
        &self,
        _key: &str,
        _still_unused: Option<crate::backend::ReplaceCheck>,
    ) -> crate::backend::BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn heal(&self, _key: &str) -> crate::backend::BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn heal_all(&self) -> crate::backend::BoxFuture<'_, Vec<(String, Error)>> {
        Box::pin(async { Vec::new() })
    }

    fn resolve(
        &self,
        _request: crate::env::ResolveRequest,
        _log: LogSink,
    ) -> crate::backend::BoxFuture<'_, Result<crate::env::Resolved>> {
        Box::pin(async { Err(crate::backend::cannot_resolve()) })
    }

    fn discard_resolution(
        &self,
        _id: openseat_types::id::BuildId,
    ) -> crate::backend::BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hubs_paths_become_the_containers() {
        let pairs = vec![
            (
                "/var/lib/openseat/run/i/abc".to_owned(),
                "/run/openseat-ctr/i/abc".to_owned(),
            ),
            ("/var/lib/openseat/run".to_owned(), "/x".to_owned()),
        ];
        assert_eq!(
            translate(&pairs, "/var/lib/openseat/run/i/abc/s"),
            "/run/openseat-ctr/i/abc/s"
        );
        assert_eq!(
            translate(&pairs, "--socket=/var/lib/openseat/run/i/abc"),
            "--socket=/run/openseat-ctr/i/abc"
        );
        // Only a whole component.
        assert_eq!(
            translate(&pairs, "/var/lib/openseat/run/i/abcd"),
            "/x/i/abcd"
        );
        assert_eq!(
            translate(&pairs, "/var/lib/openseat/running"),
            "/var/lib/openseat/running"
        );
        assert_eq!(translate(&pairs, "plain"), "plain");
    }

    #[test]
    fn an_images_path_and_language_are_kept() {
        let env = image_env(&[
            "PATH=/opt/bin:/bin".into(),
            "LANG=C.UTF-8".into(),
            "X=1".into(),
        ]);
        assert_eq!(env.path, "/opt/bin:/bin");
        assert_eq!(env.lang.as_deref(), Some("C.UTF-8"));
        assert!(image_env(&[]).path.contains("/usr/bin"));
    }

    #[test]
    fn tmp_is_a_quarter_of_the_memory_within_bounds() {
        assert_eq!(tmp_bytes(512 << 20), 128 << 20);
        assert_eq!(tmp_bytes(1 << 20), 1 << 20);
        assert_eq!(tmp_bytes(64 << 30), 1 << 30);
    }
}
