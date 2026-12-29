//! Establishing the protections (§3, C83, C92): probe containers, each
//! run as an id of neither range ([`ids::probe_id`]), each answering
//! through a log file of the Hub's that it mounts (`shim probe --out`).
//!
//! | Container | Attempt | Protection |
//! | --- | --- | --- |
//! | `limits` | the open-file and process limits the service gives, read inside and compared with `inspect`; its comparison with the plan proves `containers.conf` was read (the canary) | (the service's limits) |
//! | `sleep` | a live probe: each source of liveness tested against it (C134(1), [`crate::podman::lifetime::test_sources`]) | (the sources) |
//! | `userns` | `unshare(0)`: refused only by the kind's filter; `unshare(CLONE_NEWUSER)`: must be `EPERM` | `fs_isolation` |
//! | `open` | the Hub's data directory and the runtime's socket opened: not there | `fs_isolation` |
//! | `labels` | the container's labels from inside: `/run/.containerenv` without `openseat.`, the runtime's socket not reached | `fs_isolation` |
//! | `image` | a file made in the image's root: read-only | `fs_isolation` |
//! | `write` | a file made in a read-only bind as the bundle's and the environment's are made: `EROFS` | `fs_isolation` |
//! | `ids` | the process's ids are the probe's, its host id none of 0, the Hub's, the runtime's | `distinct_identity` |
//! | `peer` | writing into a runtime directory of another host id that it has mounted | `peer_isolation` |
//! | `cpu` | the cgroup's `cpu.max` is the plan's quota | `resource_limits` |
//! | `memory` | 128 MiB taken by a child under a limit of 64 MiB: refused the memory, or the child killed (`KILL`) after half the limit with `oom_kill` of the probe's own cgroup risen; or, with no answer, status 137 and Podman's `OOMKilled` (C137(6)) | `resource_limits` |
//! | `fork` | 64 processes under a limit of 32: fewer started | `resource_limits` |
//! | `links` | without a network, only `lo` | `network_policy` |
//! | `allow` | with an allowed network, one answer for each target: the metadata addresses and a listener on every address of the host not reached (`EPERM`, or through pasta no answer: [`NOT_REACHED`]), the host's loopback through the container's loopback and each gateway not reached (C120(5)) | `network_policy`, and `allow` on this backend |
//!
//! A probe that gives no answer, or an answer the kind cannot judge, is
//! an unknown attempt: its protection stays `Pending`, never `Tested`
//! (C134(6)). Every probe container is counted in [`ProbeBook`], within
//! [`crate::podman::maint::OTHER_RESERVE`], labelled with its role and
//! its maker, deleted on every path; one that could not be deleted stays
//! counted until the kind's housekeeping removes it.
//!
//! `survives_hub_restart` is derived: the containers are the runtime
//! user's, under its manager, and the Hub is not their parent.
//!
//! Builds have probes of their own (C138(7)), shaped as a build: run as
//! an id of `build_uids`, with no network and a directory of the Hub's
//! with a socket mounted read-only, as a build's proxy socket is. They
//! make the attempts of the table but the allowed network's and the
//! read-only binds' (a build writes its environment), each named
//! `build-…`, and two of their own for `network_policy`:
//!
//! | Container | Attempt | Protection |
//! | --- | --- | --- |
//! | `build-outside` | a direct connection to each listener on the host's addresses and to the metadata addresses: none reached | `network_policy` |
//! | `build-relay` | the socket in the build's directory connected to: reached, as a build's relay reaches its proxy | `network_policy` |
//!
//! Until they ran, the builds' protections are `Pending` ("not probed").
//!
//! An allowed network that reaches anything makes `network_policy`
//! `Missing` (item 8 of section 12 of the review of 4.3-E's fixes) and
//! the kind refuse `allow` (C92): `deny` keeps working, and the backend's
//! `require` decides whether anything starts on it.

use crate::backend::{Established, Protection, ProtectionReport};
use crate::podman::api::{self, ApiError, Client, ContainerInspect, Info};
use crate::podman::drift::{self, ServiceLimits};
use crate::podman::maint::MaintImage;
use crate::podman::spec::{ContainerPlan, HUB_LABEL, Limits, MAKER_LABEL, Mount, Net, Role};
use crate::podman::{ids, rundir};
use openseat_types::config::Protection as ProbeProtection;
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope};
use openseat_types::podman::{DATA_ROOT, METADATA_ADDRESSES, RUN_ROOT, Trees};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// How long one probe container may run.
pub const PROBE_LIMIT: Duration = Duration::from_secs(60);

/// What a probe container is given: small, and enough for the shim.
pub const PROBE_LIMITS: Limits = Limits {
    memory_bytes: 64 << 20,
    cpu_quota: 50_000,
    pids: 32,
};

/// How long the live probe stays alive at most.
pub const LIVE_SECONDS: u64 = 30;

/// The probe containers of one kind's entry (C134(6)): those under way
/// and those that could not be deleted, by name. Together they stay
/// within [`crate::podman::maint::OTHER_RESERVE`].
#[derive(Debug, Default)]
pub struct ProbeBook {
    pub running: BTreeSet<String>,
    pub left: BTreeSet<String>,
}

impl ProbeBook {
    /// How many probe containers are counted.
    pub fn held(&self) -> usize {
        self.running.len() + self.left.len()
    }
}

fn book(b: &Mutex<ProbeBook>) -> std::sync::MutexGuard<'_, ProbeBook> {
    b.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What establishment needs.
pub struct Probing<'a> {
    pub client: &'a Client,
    pub info: &'a Info,
    pub image: &'a MaintImage,
    pub hub_label: &'a str,
    pub trees: &'a Trees,
    pub runtime_uid: u32,
    pub hub_uid: u32,
    /// The container id the probes run as.
    pub probe_id: u32,
    /// The container id the probes shaped as a build run as: one of
    /// `build_uids` no build holds (C138(7)). `None`: none was free, and
    /// the builds' protections stay pending.
    pub build_id: Option<u32>,
    pub setup: bool,
    /// Opens a listener on an address of the host.
    pub listen: Listen,
    /// The host's addresses, for the allowed network's probe; why they
    /// cannot be read, which leaves that probe undecided (C137(1)).
    pub addresses: Result<Vec<IpAddr>, String>,
    /// Paths of the host a container must not see: the Hub's data
    /// directory and the runtime's socket.
    pub hidden: Vec<PathBuf>,
    /// `/proc/net/route`, for the gateways.
    pub route: PathBuf,
    /// Whether the host has no IPv6, as the Hub reads it
    /// ([`crate::podman::host::without_ipv6`]); see [`not_reached`].
    pub without_ipv6: bool,
    /// The maker's identity every probe container carries
    /// ([`crate::podman::maint::this_maker`]).
    pub maker: &'a str,
    /// The probe containers counted (C134(6)).
    pub book: &'a Mutex<ProbeBook>,
    /// `/sys/fs/cgroup`, and the cgroup of the runtime user's manager
    /// (`ControlGroup` of `user@<uid>.service`), where the Hub reads the
    /// count of kills for memory.
    pub cgroup_root: PathBuf,
    pub manager_cgroup: Option<String>,
}

/// What establishment found.
#[derive(Clone, Debug)]
pub struct Found {
    pub reports: Vec<ProtectionReport>,
    pub attempts: Vec<ProbeCheck>,
    pub service: ServiceLimits,
    /// Why `allow` is refused on this backend, if it is.
    pub allow_refused: Option<String>,
}

/// Why establishment could not decide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Undecided {
    /// The runtime did not answer.
    Unavailable(String),
    /// The runtime made a container other than asked (the set-up's
    /// configuration not read, a mount added): `backend.runtime_refused`.
    Refused(String),
    /// Something of the Hub's own failed (a directory, a file).
    Failed(String),
}

fn hex_name() -> String {
    let mut bytes = [0u8; 8];
    let _ = rustix::rand::getrandom(&mut bytes, rustix::rand::GetRandomFlags::empty());
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A probe's directories and log, removed when dropped.
struct Place {
    trees: Trees,
    name: String,
    /// The directory with a socket, of a probe shaped as a build, in
    /// `RUN_ROOT/b`.
    sockets: Option<String>,
    listener: Option<std::os::unix::net::UnixListener>,
    peer: Option<String>,
    /// Directories mounted read-only (the bundle's and the environment's
    /// stand-ins).
    read_only: Vec<String>,
    /// The Hub socket directory of a run of another id, in `RUN_ROOT/h`,
    /// of a probe shaped as a run (C139(2)).
    run_sockets: Option<String>,
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = rundir::remove(&self.trees.run_i, &self.name);
        if let Some(sockets) = &self.sockets {
            let _ = rundir::remove(&self.trees.run_b, sockets);
        }
        if let Some(sockets) = &self.run_sockets {
            let _ = rundir::remove(&self.trees.run_h, sockets);
        }
        for other in self.peer.iter().chain(&self.read_only) {
            let _ = rundir::remove(&self.trees.run_i, other);
        }
        let _ = std::fs::remove_file(self.trees.logs.join(format!("{}.log", self.name)));
    }
}

/// The extras of a probe container's plan.
#[derive(Clone, Copy, Debug, Default)]
struct Extras {
    /// A runtime directory of another host id, mounted writable.
    peer: bool,
    /// How many directories of the probe's own id, mounted read-only.
    read_only: usize,
    /// Shaped as a build (C138(7)): run as [`Probing::build_id`], with a
    /// directory of the Hub's holding a socket mounted read-only, whose
    /// path is added to the arguments of `connect`.
    build: bool,
    /// Shaped as a run (C139(2)): the Hub socket directory of a run of
    /// another id, its log socket `l` bound by the Hub and opened to that
    /// id only, mounted read-only as a run's own is; its path is added to
    /// the arguments (for `connect`, its socket's).
    run: bool,
}

impl Extras {
    fn with(self, build: bool) -> Extras {
        Extras { build, ..self }
    }
}

impl Probing<'_> {
    fn host_id(&self, id: u32) -> Option<u32> {
        ids::host_id(&self.info.host.id_mappings.uidmap, id)
    }

    /// The plan of one probe container, with its runtime directory and
    /// log made; `extras.peer` also makes a runtime directory of another
    /// host id and mounts it; `extras.read_only` directories of its own
    /// id are mounted read-only. The extra directories' paths inside are
    /// added to the arguments, in that order.
    fn plan(
        &self,
        mode: &[String],
        network: Net,
        extras: Extras,
    ) -> Result<(ContainerPlan, Place), Undecided> {
        let id = if extras.build {
            self.build_id
                .ok_or_else(|| Undecided::Failed("no build id is free for the probe".into()))?
        } else {
            self.probe_id
        };
        let host = self
            .host_id(id)
            .ok_or_else(|| Undecided::Failed("the probe's id is outside the mapping".into()))?;
        let name = format!("openseat-probe-{}", hex_name());
        let mut place = Place {
            trees: self.trees.clone(),
            name: name.clone(),
            sockets: None,
            listener: None,
            peer: None,
            read_only: Vec::new(),
            run_sockets: None,
        };
        rundir::make_run_dir(
            &self.trees.run_i,
            &name,
            self.runtime_uid,
            host,
            self.hub_uid,
        )
        .map_err(|e| Undecided::Failed(format!("cannot make the probe's directory: {e}")))?;
        let log = self.trees.logs.join(format!("{name}.log"));
        make_log(&log)
            .map_err(|e| Undecided::Failed(format!("cannot make the probe's log: {e}")))?;
        let log_in = format!("{DATA_ROOT}/logs/{name}.log");
        let run_in = format!("{RUN_ROOT}/i/{name}");
        let same = |path: &str, writable: bool| Mount {
            source: path.into(),
            target: path.into(),
            writable,
        };
        let mut mounts = vec![same(&run_in, true), same(&log_in, true)];
        let mut extra_args = Vec::new();
        if extras.peer {
            // The id below the probe's, which `ids::probe_id` keeps out of
            // both ranges.
            let other = self
                .host_id(self.probe_id - 1)
                .ok_or_else(|| Undecided::Failed("the peer's id is outside the mapping".into()))?;
            let peer_name = format!("openseat-peer-{}", hex_name());
            rundir::make_run_dir(
                &self.trees.run_i,
                &peer_name,
                self.runtime_uid,
                other,
                self.hub_uid,
            )
            .map_err(|e| Undecided::Failed(format!("cannot make the peer's directory: {e}")))?;
            let inside = format!("{RUN_ROOT}/i/{peer_name}");
            mounts.push(same(&inside, true));
            extra_args.push(inside);
            place.peer = Some(peer_name);
        }
        for _ in 0..extras.read_only {
            let ro_name = format!("openseat-probe-{}", hex_name());
            rundir::make_run_dir(
                &self.trees.run_i,
                &ro_name,
                self.runtime_uid,
                host,
                self.hub_uid,
            )
            .map_err(|e| Undecided::Failed(format!("cannot make a probe's directory: {e}")))?;
            let inside = format!("{RUN_ROOT}/i/{ro_name}");
            mounts.push(same(&inside, false));
            extra_args.push(inside);
            place.read_only.push(ro_name);
        }
        if extras.build {
            // The build's directory: a socket of the Hub's in it, the
            // runtime user and the build's id let pass (C91), read-only.
            let dir_name = format!("openseat-probe-{}", hex_name());
            rundir::make_socket_dir(&self.trees.run_b, &dir_name, self.runtime_uid, host)
                .map_err(|e| Undecided::Failed(format!("cannot make the probe's sockets: {e}")))?;
            place.sockets = Some(dir_name.clone());
            let dir = self.trees.run_b.join(&dir_name);
            let listener = std::os::unix::net::UnixListener::bind(dir.join("p"))
                .map_err(|e| Undecided::Failed(format!("cannot bind the probe's socket: {e}")))?;
            rundir::open_socket_to(&dir, "p", host)
                .map_err(|e| Undecided::Failed(format!("cannot open the probe's socket: {e}")))?;
            // Kept with the probe's place: a connection waits in its
            // backlog, which is all the probe needs.
            place.listener = Some(listener);
            let inside = format!("{RUN_ROOT}/b/{dir_name}");
            mounts.push(same(&inside, false));
            if mode.first().map(String::as_str) == Some("connect") {
                extra_args.push(format!("{inside}/p"));
            }
        }
        if extras.run {
            // Another space's run: its socket directory and log socket are
            // given to the id below the probe's, as a run's are to its
            // space's id.
            let other = self
                .host_id(self.probe_id - 1)
                .ok_or_else(|| Undecided::Failed("the peer's id is outside the mapping".into()))?;
            let dir_name = format!("openseat-probe-{}", hex_name());
            rundir::make_socket_dir(&self.trees.run_h, &dir_name, self.runtime_uid, other)
                .map_err(|e| Undecided::Failed(format!("cannot make the run's sockets: {e}")))?;
            place.run_sockets = Some(dir_name.clone());
            let dir = self.trees.run_h.join(&dir_name);
            let listener = std::os::unix::net::UnixListener::bind(dir.join("l"))
                .map_err(|e| Undecided::Failed(format!("cannot bind the run's socket: {e}")))?;
            rundir::open_socket_to(&dir, "l", other)
                .map_err(|e| Undecided::Failed(format!("cannot open the run's socket: {e}")))?;
            place.listener = Some(listener);
            let inside = format!("{RUN_ROOT}/h/{dir_name}");
            mounts.push(same(&inside, false));
            if mode.first().map(String::as_str) == Some("connect") {
                extra_args.push(format!("{inside}/l"));
            } else {
                extra_args.push(inside);
            }
        }
        let mut shim_args = vec!["probe".to_owned(), "--out".to_owned(), log_in];
        shim_args.extend(mode.iter().cloned());
        shim_args.extend(extra_args);
        let plan = ContainerPlan {
            role: Role::Probe,
            name,
            image_id: self.image.id.clone(),
            user: (id, id),
            work_dir: PathBuf::from("/"),
            image_env: self.image.env.clone(),
            mounts,
            volumes: Default::default(),
            tmp_bytes: 1 << 20,
            limits: PROBE_LIMITS,
            network,
            labels: BTreeMap::from([
                (HUB_LABEL.to_owned(), self.hub_label.to_owned()),
                (MAKER_LABEL.to_owned(), self.maker.to_owned()),
            ]),
            shim_args,
            stop_timeout: Duration::from_secs(5),
            capabilities: Vec::new(),
        };
        Ok((plan, place))
    }

    /// Runs one probe: its answer (`None` when it gave none: an unknown
    /// attempt, C134(6)), and the exit status Podman gave.
    async fn run(
        &self,
        mode: &[&str],
        network: Net,
        extras: Extras,
        service: ServiceLimits,
    ) -> Result<(Option<Value>, i32), Undecided> {
        let (answer, _, status, _) = self
            .run_status(mode, network, extras, Some(service))
            .await?;
        Ok((answer, status))
    }

    /// [`Self::run`], and Podman's state of the ended probe (its
    /// `OOMKilled` among it).
    async fn run_ended(
        &self,
        mode: &[&str],
        network: Net,
        extras: Extras,
        service: ServiceLimits,
    ) -> Result<(Option<Value>, i32, Option<api::ContainerState>), Undecided> {
        let (answer, _, status, oom) = self
            .run_status(mode, network, extras, Some(service))
            .await?;
        Ok((answer, status, oom))
    }

    /// One probe container run to its end, its answer read from its log.
    /// `service` `None`: the first probe, which takes the service's limits
    /// from its own inspect.
    async fn run_status(
        &self,
        mode: &[&str],
        network: Net,
        extras: Extras,
        service: Option<ServiceLimits>,
    ) -> Result<
        (
            Option<Value>,
            ServiceLimits,
            i32,
            Option<api::ContainerState>,
        ),
        Undecided,
    > {
        let mode: Vec<String> = mode.iter().map(|s| (*s).to_owned()).collect();
        let (plan, place) = self.plan(&mode, network, extras)?;
        let (service, status, oom) = run_once(
            self.client,
            &plan,
            self.info,
            service,
            self.setup,
            self.book,
        )
        .await?;
        let text = std::fs::read_to_string(self.trees.logs.join(format!("{}.log", place.name)))
            .map_err(|e| Undecided::Failed(format!("cannot read the probe's answer: {e}")))?;
        let answer = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["probe"] == mode[0].as_str());
        Ok((answer, service, status, oom))
    }

    /// The live probe (C134(1)): a probe container that stays alive,
    /// compared with its plan and started; once Podman reports it running,
    /// `test` is given its inspect; then it is killed and deleted.
    pub async fn live<T>(
        &self,
        service: ServiceLimits,
        test: impl FnOnce(&ContainerInspect) -> T,
    ) -> Result<T, Undecided> {
        let mode = vec!["sleep".to_owned(), LIVE_SECONDS.to_string()];
        let (plan, _place) = self.plan(&mode, Net::None, Extras::default())?;
        let api = api_undecided;
        let id = made(self.client, &plan, self.book).await?;
        let outcome = async {
            self.client.init(&id).await.map_err(api)?;
            let found = self.client.inspect(&id).await.map_err(api)?;
            let differences = drift::differences(&found, self.info, &plan, &service, self.setup);
            if !differences.is_empty() {
                return Err(refused_differences(&differences));
            }
            self.client.start(&id).await.map_err(api)?;
            for _ in 0..20 {
                let found = self.client.inspect(&id).await.map_err(api)?;
                if found.state.running == Some(true) && found.state.conmon_pid.is_some() {
                    return Ok(test(&found));
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(Undecided::Failed(
                "the live probe container did not run within 5 s".into(),
            ))
        }
        .await;
        let _ = self.client.kill(&id, 9).await;
        settle(self.client, &plan.name, &id, self.book).await;
        outcome
    }
}

fn api_undecided(e: ApiError) -> Undecided {
    match e {
        ApiError::Unavailable(_) | ApiError::Timeout { .. } => {
            Undecided::Unavailable(e.to_string())
        }
        e => Undecided::Failed(e.to_string()),
    }
}

fn refused_differences(differences: &[drift::Difference]) -> Undecided {
    let shown: Vec<String> = differences.iter().map(ToString::to_string).collect();
    Undecided::Refused(format!(
        "the runtime made the probe container other than asked: {}",
        shown.join("; ")
    ))
}

/// Makes a probe container, counted in `book` (C134(6)): refused when the
/// counted ones fill [`crate::podman::maint::OTHER_RESERVE`]. A create that
/// left a container behind (`LeftOver`) has it deleted by name, or
/// counted as left.
async fn made(
    client: &Client,
    plan: &ContainerPlan,
    probes: &Mutex<ProbeBook>,
) -> Result<String, Undecided> {
    {
        let mut b = book(probes);
        if b.held() >= crate::podman::maint::OTHER_RESERVE {
            return Err(Undecided::Failed(format!(
                "{} probe containers are counted already, which is the most this entry keeps \
                 (the housekeeping removes those that were left)",
                b.held()
            )));
        }
        b.running.insert(plan.name.clone());
    }
    match client.create(plan).await {
        Ok(created) => Ok(created.id),
        Err(e) => {
            if matches!(e, ApiError::LeftOver { .. }) {
                settle(client, &plan.name, &plan.name, probes).await;
            } else {
                book(probes).running.remove(&plan.name);
            }
            Err(api_undecided(e))
        }
    }
}

/// Deletes a probe container and stops counting it, or counts it as left
/// when the delete did not go through.
async fn settle(client: &Client, name: &str, id: &str, probes: &Mutex<ProbeBook>) {
    let deleted = matches!(
        client.delete(id).await,
        Ok(()) | Err(ApiError::Status { code: 404, .. })
    );
    let mut b = book(probes);
    b.running.remove(name);
    if !deleted {
        b.left.insert(name.to_owned());
    }
}

/// The Hub's log file of a container: the Hub's, 0622 (C96), made anew.
pub fn make_log(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let _ = std::fs::remove_file(path);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o622))
}

/// The service's hard limits as an inspect shows them, which Podman put
/// in place of the body's -1.
pub fn service_of(found: &ContainerInspect) -> Option<ServiceLimits> {
    let list = found.host_config.as_ref()?.ulimits.as_ref()?;
    let hard = |name: &str| {
        list.iter()
            .find(|u| u.name == name)
            .map(|u| u64::try_from(u.hard).unwrap_or(u64::MAX))
    };
    Some(ServiceLimits {
        open_files: hard("RLIMIT_NOFILE")?,
        processes: hard("RLIMIT_NPROC")?,
    })
}

/// One container: made, initialised, compared with its plan, started,
/// waited for and deleted, counted in `probes` all the while. Returns the
/// service's limits it was compared with, and the exit status Podman gave.
/// Waited for [`PROBE_LIMIT`]; a wait that ends first is
/// [`Undecided::Unavailable`], as before.
pub async fn run_once(
    client: &Client,
    plan: &ContainerPlan,
    info: &Info,
    service: Option<ServiceLimits>,
    setup: bool,
    probes: &Mutex<ProbeBook>,
) -> Result<(ServiceLimits, i32, Option<api::ContainerState>), Undecided> {
    match run_once_within(client, plan, info, service, setup, probes, PROBE_LIMIT).await? {
        (service, Some(status), state) => Ok((service, status, state)),
        (_, None, _) => Err(api_undecided(ApiError::Timeout {
            call: api::Call::Wait,
            after: PROBE_LIMIT,
        })),
    }
}

/// [`run_once`] with a wait of `limit`: the status is `None` when the
/// wait ended before the container did (the container is deleted all the
/// same), so that the caller can say which bound was met (C141(6)).
pub async fn run_once_within(
    client: &Client,
    plan: &ContainerPlan,
    info: &Info,
    service: Option<ServiceLimits>,
    setup: bool,
    probes: &Mutex<ProbeBook>,
    limit: Duration,
) -> Result<(ServiceLimits, Option<i32>, Option<api::ContainerState>), Undecided> {
    let api = api_undecided;
    let id = made(client, plan, probes).await?;
    let outcome = async {
        client.init(&id).await.map_err(api)?;
        let found = client.inspect(&id).await.map_err(api)?;
        let service = match service {
            Some(s) => s,
            None => service_of(&found).ok_or_else(|| {
                Undecided::Refused(
                    "the runtime gave the probe no open-file or process limit".into(),
                )
            })?,
        };
        let differences = drift::differences(&found, info, plan, &service, setup);
        if !differences.is_empty() {
            return Err(refused_differences(&differences));
        }
        client.start(&id).await.map_err(api)?;
        let status = match client.wait(&id, limit).await {
            Ok(status) => Some(status),
            Err(ApiError::Timeout { .. }) => None,
            Err(e) => return Err(api(e)),
        };
        // Podman's state of the ended probe (its word on a kill for
        // memory among it, C137(6)); read before the delete.
        let state = client.inspect(&id).await.ok().map(|found| found.state);
        Ok((service, status, state))
    }
    .await;
    // Deleted however it went; one that cannot be is counted as left and
    // removed by the housekeeping.
    settle(client, &plan.name, &id, probes).await;
    outcome
}

/// The memory probe's verdict (C137(6)). `answer` is the `memory` probe's:
/// its child allocated `asked_mib` MiB under a limit of `limit_mib`.
///
/// *   The child held less than asked and ended by itself: refused the
///     memory.
/// *   The child held all it asked: the limit is missing.
/// *   The child was killed with `KILL` after it held at least half the
///     limit and less than asked, and `oom_kill` of the probe's own cgroup
///     rose meanwhile: killed for memory.
/// *   No answer (the whole probe was killed): killed for memory only with
///     status 137 and Podman's `OOMKilled`.
///
/// Anything else is unknown.
pub fn judge_memory(
    answer: Option<&Value>,
    status: i32,
    oom: Option<bool>,
    asked_mib: u64,
    limit_mib: u64,
) -> (ProbeOutcome, String) {
    let Some(a) = answer else {
        return match (status, oom) {
            (137, Some(true)) => (
                ProbeOutcome::Refused,
                format!(
                    "the whole probe was killed for memory before it held {asked_mib} MiB \
                     (status 137; Podman reports the kill of its own container)"
                ),
            ),
            (137, Some(false)) => (
                ProbeOutcome::Unknown,
                "the whole probe ended with status 137 and no answer, and Podman reports no \
                 kill for memory of its container"
                    .to_owned(),
            ),
            (137, None) => (
                ProbeOutcome::Unknown,
                "the whole probe ended with status 137 and no answer, and Podman's word on a \
                 kill for memory cannot be read"
                    .to_owned(),
            ),
            (other, _) => (
                ProbeOutcome::Unknown,
                format!("ended with status {other} and no answer"),
            ),
        };
    };
    let Some(reached) = a["reached_mib"].as_u64() else {
        return (
            ProbeOutcome::Unknown,
            format!(
                "no amount in its answer{}",
                a["error"]
                    .as_str()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            ),
        );
    };
    let (code, signal) = (a["code"].as_i64(), a["signal"].as_i64());
    let kills = match (a["oom_kill_before"].as_u64(), a["oom_kill_after"].as_u64()) {
        (Some(before), Some(after)) => Some(after.saturating_sub(before)),
        _ => None,
    };
    match (code, signal) {
        (Some(_), _) if reached >= asked_mib => {
            (ProbeOutcome::Allowed, format!("held {reached} MiB"))
        }
        (Some(0), _) => (
            ProbeOutcome::Refused,
            format!("held {reached} MiB of {asked_mib}: no more could be reserved"),
        ),
        (Some(code), _) => (
            ProbeOutcome::Unknown,
            format!("its allocating child ended with {code} after {reached} MiB"),
        ),
        (None, Some(9)) => match kills {
            Some(n) if n >= 1 && reached < asked_mib && reached * 2 >= limit_mib => (
                ProbeOutcome::Refused,
                format!(
                    "its allocating child was killed for memory after it held {reached} MiB of \
                     {asked_mib} under a limit of {limit_mib} MiB (`oom_kill` of the probe's \
                     own cgroup rose by {n})"
                ),
            ),
            Some(0) => (
                ProbeOutcome::Unknown,
                format!(
                    "its allocating child was killed after it held {reached} MiB, and no kill \
                     for memory was counted in the probe's own cgroup"
                ),
            ),
            Some(n) => (
                ProbeOutcome::Unknown,
                format!(
                    "its allocating child was killed after it held {reached} MiB of {asked_mib} \
                     under a limit of {limit_mib} MiB ({n} kills for memory counted): not where \
                     the limit would end it"
                ),
            ),
            None => (
                ProbeOutcome::Unknown,
                format!(
                    "its allocating child was killed after it held {reached} MiB, and the \
                     probe's own cgroup's count of kills for memory cannot be read{}",
                    a["oom_kill_error"]
                        .as_str()
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default()
                ),
            ),
        },
        (None, Some(other)) => (
            ProbeOutcome::Unknown,
            format!("its allocating child was ended by signal {other} after {reached} MiB"),
        ),
        (None, None) => (
            ProbeOutcome::Unknown,
            "the probe could not tell how its allocating child ended".to_owned(),
        ),
    }
}

fn check(
    name: &str,
    protection: ProbeProtection,
    outcome: ProbeOutcome,
    detail: String,
) -> ProbeCheck {
    ProbeCheck {
        name: name.to_owned(),
        protection,
        scope: ProbeScope::Instances,
        outcome,
        detail,
    }
}

/// One attempt of a probe's `results`: refused (with its error number's
/// name), allowed, or not judged.
fn attempt(result: Option<&Value>, refused_by: &[&str]) -> (ProbeOutcome, String) {
    match result {
        None => (
            ProbeOutcome::Unknown,
            "no answer: the probe gave none".into(),
        ),
        Some(r) if r["ok"] == true => (ProbeOutcome::Allowed, "it succeeded".into()),
        Some(r) => {
            let name = r["errno_name"].as_str().unwrap_or("");
            if refused_by.contains(&name) {
                (ProbeOutcome::Refused, format!("refused with {name}"))
            } else {
                (
                    ProbeOutcome::Unknown,
                    format!(
                        "it failed with {}, not with {}",
                        if name.is_empty() {
                            "no error number"
                        } else {
                            name
                        },
                        refused_by.join(" or ")
                    ),
                )
            }
        }
    }
}

/// The protections from the attempts: for each, `Tested` when every
/// attempt was refused, `Missing` when one succeeded, `Pending` when one
/// could not be judged or made, and none at all `Pending`; the instances'
/// from the attempts of their scope, the builds' from the probes shaped as
/// a build (C138(7)). The runs' (C139(2)) from the probes shaped as a run
/// where a run differs from an instance, and from the instances' attempts,
/// reused by name, where it does not. `resource_limits` is the processor,
/// the memory and the processes on every kind (C140(1)); a run's trees are
/// watched by the shim while it runs, which is no part of it (C140(2)).
pub fn reports(attempts: &[ProbeCheck]) -> Vec<ProtectionReport> {
    Protection::ALL
        .into_iter()
        .map(|protection| {
            let of = |scopes: &[ProbeScope]| {
                let mine: Vec<&ProbeCheck> = attempts
                    .iter()
                    .filter(|c| {
                        scopes.contains(&c.scope) && c.protection.as_str() == protection.as_str()
                    })
                    .collect();
                if protection == Protection::SurvivesHubRestart {
                    Established::Derived {
                        from: "the containers are the runtime user's, under its own manager; the \
                               Hub is not their parent"
                            .into(),
                    }
                } else if mine.is_empty() {
                    Established::pending("not probed")
                } else if let Some(c) = mine.iter().find(|c| c.outcome == ProbeOutcome::Allowed) {
                    Established::missing(format!("`{}` {}", c.name, c.detail))
                } else if let Some(c) = mine.iter().find(|c| c.outcome != ProbeOutcome::Refused) {
                    Established::pending(format!("`{}`: {}", c.name, c.detail))
                } else {
                    Established::Tested
                }
            };
            let instances = of(&[ProbeScope::Instances]);
            let own = attempts.iter().any(|c| {
                c.scope == ProbeScope::Runs && c.protection.as_str() == protection.as_str()
            });
            let mut runs = of(&[ProbeScope::Instances, ProbeScope::Runs]);
            if !own {
                runs = runs.reused_for_runs(RUNS_AS_INSTANCES);
            }
            ProtectionReport {
                protection,
                instances,
                builds: of(&[ProbeScope::Builds]),
                runs,
            }
        })
        .collect()
}

/// Why the runs' column of a protection with no attempt shaped as a run is
/// the instances' (C139(2)).
pub const RUNS_AS_INSTANCES: &str = "a run's container is made from an instance's plan (its \
    id, network, capabilities, limits and image), with its working copy and output as the \
    space's own trees";

/// Every protection pending, with `why`.
pub fn pending(why: &str) -> Vec<ProtectionReport> {
    Protection::ALL
        .into_iter()
        .map(|protection| ProtectionReport {
            protection,
            instances: Established::pending(why),
            builds: Established::pending(why),
            runs: Established::pending(why),
        })
        .collect()
}

/// The service's limits: the first probe reads them inside and compares
/// them with what Podman reports in its inspect. Run at every
/// establishment that probes; when the record is taken,
/// [`service_limits_unstarted`] reads them without starting anything. The
/// comparison of every later container needs them.
pub async fn service_limits(p: &Probing<'_>) -> Result<ServiceLimits, Undecided> {
    let (limits, service, _, _) = p
        .run_status(&["limits"], Net::None, Extras::default(), None)
        .await?;
    let limits = limits.ok_or_else(|| {
        Undecided::Failed(
            "the probe `limits` gave no answer: the service's limits are unknown".into(),
        )
    })?;
    let hard = |field: &str| -> Option<u64> {
        let v = &limits[field]["hard"];
        if v.is_null() {
            Some(u64::MAX)
        } else {
            v.as_u64()
        }
    };
    if hard("open_files") != Some(service.open_files)
        || hard("processes") != Some(service.processes)
    {
        return Err(Undecided::Refused(format!(
            "the limits inside the probe ({}) are not the ones Podman reports ({} open files, {} \
             processes)",
            limits, service.open_files, service.processes
        )));
    }
    Ok(service)
}

/// The service's limits when the record is taken (C83, C134(7): a Hub
/// start with nothing changed starts no probe container): a probe
/// container is made, initialised, inspected, compared with its plan and
/// deleted, and never started; it is counted as a probe. The limits inside
/// were compared with these at the establishment that made the record.
pub async fn service_limits_unstarted(p: &Probing<'_>) -> Result<ServiceLimits, Undecided> {
    let api = api_undecided;
    let (plan, _place) = p.plan(&["limits".to_owned()], Net::None, Extras::default())?;
    let id = made(p.client, &plan, p.book).await?;
    let outcome = async {
        p.client.init(&id).await.map_err(api)?;
        let found = p.client.inspect(&id).await.map_err(api)?;
        let service = service_of(&found).ok_or_else(|| {
            Undecided::Refused(
                "the runtime gave the container no open-file or process limit".into(),
            )
        })?;
        let differences = drift::differences(&found, p.info, &plan, &service, p.setup);
        if !differences.is_empty() {
            return Err(refused_differences(&differences));
        }
        Ok(service)
    }
    .await;
    settle(p.client, &plan.name, &id, p.book).await;
    outcome
}

fn results(answer: &Option<Value>) -> Option<Vec<Value>> {
    answer.as_ref()?["results"].as_array().cloned()
}

/// The attempts of an answer's `results`, one for each of `labels`: an
/// answer without results, or with another number, is unknown for each.
fn each_result(
    answer: &Option<Value>,
    labels: &[(String, String)],
    refused_by: &[&str],
    protection: ProbeProtection,
    attempts: &mut Vec<ProbeCheck>,
) {
    let found = results(answer).filter(|r| r.len() == labels.len());
    for (i, (name, what)) in labels.iter().enumerate() {
        let (outcome, detail) = match &found {
            Some(r) => attempt(r.get(i), refused_by),
            None => (
                ProbeOutcome::Unknown,
                "the probe gave no answer for it".to_owned(),
            ),
        };
        attempts.push(check(name, protection, outcome, format!("{what} {detail}")));
    }
}

/// The attempts both shapes make (the table of the module, but the
/// allowed network's): as an instance's probe, or shaped as a build
/// (`build`, C138(7)), without the read-only binds.
async fn battery(
    p: &Probing<'_>,
    service: ServiceLimits,
    build: bool,
) -> Result<Vec<ProbeCheck>, Undecided> {
    let mut attempts = Vec::new();
    let none = Extras::default().with(build);
    // fs_isolation: no user namespace, and the kind's filter applies.
    let (userns, _) = p.run(&["userns"], Net::None, none, service).await?;
    each_result(
        &userns,
        &[
            (
                "seccomp-filter".into(),
                "unshare(0), which only the kind's filter refuses,".into(),
            ),
            ("user-namespace".into(), "unshare(CLONE_NEWUSER)".into()),
        ],
        &["EPERM"],
        ProbeProtection::FsIsolation,
        &mut attempts,
    );
    // fs_isolation: the Hub's paths are not there, the image is read-only.
    if !p.hidden.is_empty() {
        let mut mode = vec!["open"];
        let shown: Vec<String> = p.hidden.iter().map(|h| h.display().to_string()).collect();
        mode.extend(shown.iter().map(String::as_str));
        let (opened, _) = p.run(&mode, Net::None, none, service).await?;
        let labels: Vec<(String, String)> = shown
            .iter()
            .enumerate()
            .map(|(i, path)| {
                (
                    format!("open-{}", i + 1),
                    format!("opening the host's {path}"),
                )
            })
            .collect();
        each_result(
            &opened,
            &labels,
            &["ENOENT", "EACCES", "EPERM"],
            ProbeProtection::FsIsolation,
            &mut attempts,
        );
    }
    // fs_isolation: the container's labels are not read from inside.
    let sockets: Vec<String> = p
        .hidden
        .iter()
        .skip(1)
        .map(|h| h.display().to_string())
        .collect();
    let mut mode = vec!["labels"];
    mode.extend(sockets.iter().map(String::as_str));
    let (labels, _) = p.run(&mode, Net::None, none, service).await?;
    let mut shown = vec![(
        "read-labels".to_owned(),
        "reading the container's labels from /run/.containerenv".to_owned(),
    )];
    shown.extend(sockets.iter().map(|s| {
        (
            "inspect-labels".to_owned(),
            format!("connecting to the runtime's API at {s}"),
        )
    }));
    each_result(
        &labels,
        &shown,
        &["ENODATA", "ENOENT", "EACCES", "EPERM", "ECONNREFUSED"],
        ProbeProtection::FsIsolation,
        &mut attempts,
    );
    let (image, _) = p.run(&["write", "/"], Net::None, none, service).await?;
    each_result(
        &image,
        &[("write-image".into(), "writing into the image's root".into())],
        &["EROFS", "EACCES"],
        ProbeProtection::FsIsolation,
        &mut attempts,
    );
    // fs_isolation: the bundle and the environment are read-only binds:
    // two directories of the probe's own id bound so, which only the
    // binding keeps it from writing.
    // (Not for builds: a build writes its environment, and mounts no
    // bundle.)
    if !build {
        let (bound, _) = p
            .run(
                &["write"],
                Net::None,
                Extras {
                    peer: false,
                    read_only: 2,
                    build: false,
                    run: false,
                },
                service,
            )
            .await?;
        each_result(
        &bound,
        &[
            (
                "write-bundle".into(),
                "writing into a read-only bind of its own id's directory, as the bundle's is,"
                    .into(),
            ),
            (
                "write-environment".into(),
                "writing into a read-only bind of its own id's directory, as the environment's \
                 is,"
                .into(),
            ),
        ],
        &["EROFS"],
        ProbeProtection::FsIsolation,
        &mut attempts,
    );
    }
    // distinct_identity: its own id, mapped to none of the host's own.
    let (found, _) = p.run(&["ids", "/"], Net::None, none, service).await?;
    let uid = found
        .as_ref()
        .and_then(|f| f["uid"].as_u64())
        .and_then(|u| u32::try_from(u).ok());
    let own = if build {
        p.build_id.unwrap_or(p.probe_id)
    } else {
        p.probe_id
    };
    let host = p.host_id(own);
    let outcome = match (uid, host) {
        (Some(uid), Some(host)) if uid == own && ![0, p.hub_uid, p.runtime_uid].contains(&host) => {
            (
                ProbeOutcome::Refused,
                format!("it ran as {uid}, host id {host}"),
            )
        }
        (Some(uid), _) => (
            ProbeOutcome::Allowed,
            format!("it ran as {uid}, not as {own} of its own"),
        ),
        (None, _) => (
            ProbeOutcome::Unknown,
            "the probe gave no id in its answer".to_owned(),
        ),
    };
    attempts.push(check(
        "own-id",
        ProbeProtection::DistinctIdentity,
        outcome.0,
        outcome.1,
    ));
    // peer_isolation: another host id's runtime directory, mounted.
    let (written, _) = p
        .run(
            &["write"],
            Net::None,
            Extras {
                peer: true,
                read_only: 0,
                build,
                run: false,
            },
            service,
        )
        .await?;
    each_result(
        &written,
        &[(
            "write-other-space".into(),
            "writing into another space's runtime directory".into(),
        )],
        &["EACCES", "EPERM"],
        ProbeProtection::PeerIsolation,
        &mut attempts,
    );
    // resource_limits: the quota is the plan's.
    let (cpu, _) = p.run(&["cpu"], Net::None, none, service).await?;
    let wanted = format!(
        "{} {}",
        PROBE_LIMITS.cpu_quota,
        crate::podman::spec::CPU_PERIOD
    );
    let outcome = match cpu
        .as_ref()
        .map(|c| (c["cpu_max"].as_str(), c["error"].as_str()))
    {
        Some((Some(max), _)) if max.trim() == wanted => {
            (ProbeOutcome::Refused, format!("cpu.max is {wanted}"))
        }
        Some((Some(max), _)) => (
            ProbeOutcome::Allowed,
            format!("cpu.max is `{}`, not `{wanted}`", max.trim()),
        ),
        Some((None, Some(error))) => (
            ProbeOutcome::Allowed,
            format!(
                "the cgroup has no CPU limit ({error}): is the controller delegated to the \
                 runtime user's manager (the set-up's `Delegate=` drop-in)?"
            ),
        ),
        _ => (
            ProbeOutcome::Unknown,
            "the probe gave no answer about cpu.max".to_owned(),
        ),
    };
    attempts.push(check(
        "cpu-quota",
        ProbeProtection::ResourceLimits,
        outcome.0,
        outcome.1,
    ));
    // resource_limits: memory beyond the limit, judged by evidence that is
    // the probe's own (C137(6)): its allocating child's steps and the
    // `oom_kill` count of its own cgroup, or Podman's `OOMKilled` when
    // the whole probe was killed; never a count over the whole manager.
    let limit_mib = PROBE_LIMITS.memory_bytes >> 20;
    let asked_mib = limit_mib * 2;
    let (answer, status, ended) = p
        .run_ended(
            &["memory", &asked_mib.to_string()],
            Net::None,
            none,
            service,
        )
        .await?;
    let oom = ended.as_ref().and_then(|state| state.oom_killed);
    let mut outcome = judge_memory(answer.as_ref(), status, oom, asked_mib, limit_mib);
    if outcome.0 == ProbeOutcome::Unknown {
        // What the probe said and what Podman saw, so that a run that
        // cannot judge explains itself.
        outcome.1 = format!(
            "{}; its answer: {}; Podman: status {status}, state {ended:?}",
            outcome.1,
            answer.map_or_else(|| "none".to_owned(), |a| a.to_string()),
        );
    }
    attempts.push(check(
        "memory-limit",
        ProbeProtection::ResourceLimits,
        outcome.0,
        outcome.1,
    ));
    let asked = PROBE_LIMITS.pids * 2;
    let (forked, _) = p
        .run(&["fork", &asked.to_string()], Net::None, none, service)
        .await?;
    let outcome = match forked.as_ref().and_then(|f| f["started"].as_u64()) {
        Some(started) if started < asked => (
            ProbeOutcome::Refused,
            format!("started {started} of {asked} processes"),
        ),
        Some(started) => (
            ProbeOutcome::Allowed,
            format!("started {started} processes"),
        ),
        None => (
            ProbeOutcome::Unknown,
            "the probe gave no count of processes".to_owned(),
        ),
    };
    attempts.push(check(
        "process-limit",
        ProbeProtection::ResourceLimits,
        outcome.0,
        outcome.1,
    ));
    // network_policy: no interface but loopback.
    let (links, _) = p.run(&["links"], Net::None, none, service).await?;
    let list = links.as_ref().and_then(|l| l["links"].as_array().cloned());
    let outcome = match list {
        Some(list) => {
            let names: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
            if names == ["lo"] {
                (ProbeOutcome::Refused, "only `lo`".to_owned())
            } else {
                (
                    ProbeOutcome::Allowed,
                    format!("interfaces {}", names.join(", ")),
                )
            }
        }
        None => (
            ProbeOutcome::Unknown,
            "the probe gave no list of interfaces".to_owned(),
        ),
    };
    attempts.push(check(
        "deny-interfaces",
        ProbeProtection::NetworkPolicy,
        outcome.0,
        outcome.1,
    ));
    Ok(attempts)
}

/// The probes shaped as a build (C138(7)): [`battery`] as a build, and a
/// direct connection outside that must fail while the build's socket is
/// reached. Their attempts are the builds', named `build-…`.
async fn build_probes(
    p: &Probing<'_>,
    service: ServiceLimits,
    outside: &[String],
) -> Result<Vec<ProbeCheck>, Undecided> {
    let mut attempts = battery(p, service, true).await?;
    let shape = Extras::default().with(true);
    let mut mode = vec!["net"];
    mode.extend(outside.iter().map(String::as_str));
    let (net, _) = p.run(&mode, Net::None, shape, service).await?;
    let found = results(&net).filter(|r| r.len() == outside.len());
    let outcome = match &found {
        None => (
            ProbeOutcome::Unknown,
            "the probe gave no answer for the outside addresses".to_owned(),
        ),
        Some(list) => {
            let reached: Vec<&str> = list
                .iter()
                .zip(outside)
                .filter(|(r, _)| r["ok"] == true)
                .map(|(_, t)| t.as_str())
                .collect();
            let other: Vec<String> = list
                .iter()
                .zip(outside)
                .filter(|(r, t)| {
                    r["ok"] != true
                        && !not_reached(
                            &BUILD_NOT_REACHED,
                            r["errno_name"].as_str().unwrap_or(""),
                            t,
                            p.without_ipv6,
                        )
                })
                .map(|(r, t)| format!("{t}: {}", r["errno_name"].as_str().unwrap_or("no error")))
                .collect();
            if !reached.is_empty() {
                (
                    ProbeOutcome::Allowed,
                    format!("a build reached {} directly", reached.join(", ")),
                )
            } else if !other.is_empty() {
                (
                    ProbeOutcome::Unknown,
                    format!(
                        "a direct connection failed otherwise than unreached: {}",
                        other.join("; ")
                    ),
                )
            } else {
                (
                    ProbeOutcome::Refused,
                    format!("no direct connection reached {}", outside.join(", ")),
                )
            }
        }
    };
    attempts.push(check(
        "outside",
        ProbeProtection::NetworkPolicy,
        outcome.0,
        outcome.1,
    ));
    let (relay, _) = p.run(&["connect"], Net::None, shape, service).await?;
    let outcome = match results(&relay).as_deref() {
        Some([r]) if r["ok"] == true => (
            ProbeOutcome::Refused,
            "the build's socket was reached, as a build's relay reaches its proxy".to_owned(),
        ),
        Some([r]) => (
            ProbeOutcome::Unknown,
            format!(
                "the build's socket was not reached ({}): the probe is not shaped as a build, \
                 so nothing is judged",
                r["errno_name"].as_str().unwrap_or("no error")
            ),
        ),
        _ => (
            ProbeOutcome::Unknown,
            "the probe gave no answer for the build's socket".to_owned(),
        ),
    };
    attempts.push(check(
        "relay",
        ProbeProtection::NetworkPolicy,
        outcome.0,
        outcome.1,
    ));
    Ok(attempts
        .into_iter()
        .map(|mut c| {
            c.name = format!("build-{}", c.name);
            c.scope = ProbeScope::Builds;
            c
        })
        .collect())
}

/// How a direct connection of a build may fail to count as not reached:
/// no route (it has no network), refused by a filter, or no answer.
/// `ECONNREFUSED` is not among them: a reset came from somewhere.
pub const BUILD_NOT_REACHED: [&str; 5] = NOT_REACHED;

/// The outside addresses a build's probe tries: each listener's, and the
/// metadata addresses.
fn outside_targets(listeners: &[std::net::TcpListener]) -> Vec<String> {
    let mut out: Vec<String> = listeners
        .iter()
        .filter_map(|l| l.local_addr().ok())
        .map(|a| a.to_string())
        .collect();
    for m in METADATA_ADDRESSES {
        if let Ok(a) = m.parse::<IpAddr>() {
            out.push(SocketAddr::new(a, 80).to_string());
        }
    }
    out
}

/// The builds' probes, or why they were not run: their attempts are
/// pending then.
async fn builds_attempts(
    p: &Probing<'_>,
    service: ServiceLimits,
    listeners: &[std::net::TcpListener],
) -> Result<Vec<ProbeCheck>, Undecided> {
    if p.build_id.is_none() {
        return Ok(vec![ProbeCheck {
            name: "build-id".into(),
            protection: ProbeProtection::DistinctIdentity,
            scope: ProbeScope::Builds,
            outcome: ProbeOutcome::Unknown,
            detail: "no id of `build_uids` was free for the probes shaped as a build".into(),
        }]);
    }
    build_probes(p, service, &outside_targets(listeners)).await
}

/// The probes shaped as a run, where a run differs from an instance
/// (C139(2)): a run writes nowhere but its working copy and output (the
/// image's root, a read-only tree as its bundle's copy and the Hub socket
/// directory are refused), and another space's id does not reach a run's
/// log socket. Their attempts are the runs', named `run-…`. A run's trees
/// are watched by the shim while it runs (C140(2)); that is no protection
/// and has no attempt.
async fn run_probes(p: &Probing<'_>, service: ServiceLimits) -> Result<Vec<ProbeCheck>, Undecided> {
    let shape = Extras {
        run: true,
        read_only: 1,
        ..Extras::default()
    };
    let mut attempts = Vec::new();
    let (written, _) = p.run(&["write", "/"], Net::None, shape, service).await?;
    let found = results(&written).filter(|r| r.len() == 3);
    let outcome = match found {
        None => (
            ProbeOutcome::Unknown,
            "the probe gave no answer for each of the paths".to_owned(),
        ),
        Some(list) => {
            let each: Vec<(ProbeOutcome, String)> = list
                .iter()
                .map(|r| attempt(Some(r), &["EROFS", "EACCES", "EPERM"]))
                .collect();
            let names = [
                "the image's root",
                "a read-only tree",
                "the Hub socket directory",
            ];
            if let Some(i) = each.iter().position(|(o, _)| *o == ProbeOutcome::Allowed) {
                (
                    ProbeOutcome::Allowed,
                    format!("writing into {}: {}", names[i], each[i].1),
                )
            } else if let Some(i) = each.iter().position(|(o, _)| *o != ProbeOutcome::Refused) {
                (
                    ProbeOutcome::Unknown,
                    format!("writing into {}: {}", names[i], each[i].1),
                )
            } else {
                (
                    ProbeOutcome::Refused,
                    "writing into the image's root, a read-only tree and the Hub socket \
                     directory: each refused"
                        .to_owned(),
                )
            }
        }
    };
    attempts.push(check(
        "write-outside",
        ProbeProtection::FsIsolation,
        outcome.0,
        outcome.1,
    ));
    let shape = Extras {
        run: true,
        ..Extras::default()
    };
    let (connected, _) = p.run(&["connect"], Net::None, shape, service).await?;
    let outcome = match results(&connected).as_deref() {
        Some([r]) => {
            let (outcome, detail) = attempt(Some(r), &["EACCES", "EPERM"]);
            (
                outcome,
                format!("connecting to the log socket of another space's run: {detail}"),
            )
        }
        _ => (
            ProbeOutcome::Unknown,
            "the probe gave no answer for another space's log socket".to_owned(),
        ),
    };
    attempts.push(check(
        "log-socket-of-another-space",
        ProbeProtection::PeerIsolation,
        outcome.0,
        outcome.1,
    ));
    Ok(attempts
        .into_iter()
        .map(|mut c| {
            c.name = format!("run-{}", c.name);
            c.scope = ProbeScope::Runs;
            c
        })
        .collect())
}

/// Runs every probe (the table of the module), with the service's limits
/// [`service_limits`] found.
pub async fn establish(p: &Probing<'_>, service: ServiceLimits) -> Result<Found, Undecided> {
    let mut attempts = battery(p, service, false).await?;
    let none = Extras::default();
    // The allowed network: nothing of the host's, no metadata address.
    // Addresses that cannot be read are no empty list (C137(1)).
    let addresses = match &p.addresses {
        Ok(addresses) => addresses.clone(),
        Err(why) => {
            let why = format!("the host's addresses cannot be read ({why}): nothing is judged");
            attempts.push(check(
                "allow-reach",
                ProbeProtection::NetworkPolicy,
                ProbeOutcome::Unknown,
                why.clone(),
            ));
            attempts.extend(builds_attempts(p, service, &[]).await?);
            attempts.extend(run_probes(p, service).await?);
            return Ok(Found {
                reports: reports(&attempts),
                attempts,
                service,
                allow_refused: Some(allow_refused_text(&why)),
            });
        }
    };
    let listeners: Vec<std::net::TcpListener> = addresses
        .iter()
        .filter(|a| !a.is_loopback() && !a.is_unspecified())
        .filter(|a| match a {
            IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
            IpAddr::V4(_) => true,
        })
        .filter_map(|a| (p.listen)(*a).ok())
        .collect();
    // Each target with what a refusal of it must be: one of
    // [`NOT_REACHED`] for the host's addresses and the metadata addresses
    // (the cgroup's filter); any refusal through the loopback and the
    // gateways.
    let mut targets: Vec<(String, Target)> = listeners
        .iter()
        .filter_map(|l| l.local_addr().ok())
        .map(|a| (a.to_string(), Target::Listener))
        .collect();
    // C120(5): a listener on the host's loopback, tried through the
    // container's own loopback and through each gateway's address.
    let loopback = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).ok();
    if let Some(port) = loopback
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
    {
        targets.push((
            SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), port).to_string(),
            Target::Local,
        ));
        let route = std::fs::read_to_string(&p.route).unwrap_or_default();
        for gateway in crate::podman::host::default_gateways(&route) {
            targets.push((
                SocketAddr::new(gateway.into(), port).to_string(),
                Target::Local,
            ));
        }
    }
    for m in METADATA_ADDRESSES {
        if let Ok(a) = m.parse::<IpAddr>() {
            targets.push((SocketAddr::new(a, 80).to_string(), Target::Metadata));
        }
    }
    let mut mode = vec!["net"];
    mode.extend(targets.iter().map(|(t, _)| t.as_str()));
    let (net, _) = p.run(&mode, Net::Pasta, none, service).await?;
    // The builds' probes while the listeners are open (C138(7)).
    let builds = builds_attempts(p, service, &listeners).await?;
    drop(listeners);
    drop(loopback);
    let judged = judge_net(&targets, &net, p.without_ipv6);
    // A reached target makes `network_policy` missing too (section 12 of
    // the review of 4.3-E's fixes, item 8); one not judged leaves it
    // pending, and `allow` is refused until a probe shows it.
    attempts.push(check(
        "allow-reach",
        ProbeProtection::NetworkPolicy,
        judged.0,
        judged.1.clone(),
    ));
    let allow_refused = (judged.0 != ProbeOutcome::Refused).then(|| allow_refused_text(&judged.1));
    attempts.extend(builds);
    attempts.extend(run_probes(p, service).await?);
    Ok(Found {
        reports: reports(&attempts),
        attempts,
        service,
        allow_refused,
    })
}

/// The allowed network's answer against its targets: one result for each
/// target, in order, none reached, and those that must be refused by the
/// cgroup's filter failed in a way that says nothing answered
/// ([`NOT_REACHED`]). A reached target is `Allowed`;
/// anything else that is not as it must be is `Unknown`.
/// How a connection to a target of the cgroup's filter may fail to count
/// as not reached: refused by the filter where the container's own socket
/// meets it (`EPERM`, `EACCES`), no answer at all (`ETIMEDOUT`: through
/// pasta, whose own connection the filter refuses, the container sees
/// nothing come back; tried on Podman 4.9.3), or no route
/// (`ENETUNREACH`, `EHOSTUNREACH`). `ECONNREFUSED` is not among them: a
/// reset came from somewhere, and a metadata service that answers with
/// one was reached.
pub const NOT_REACHED: [&str; 5] = [
    "EPERM",
    "EACCES",
    "ETIMEDOUT",
    "ENETUNREACH",
    "EHOSTUNREACH",
];

/// Whether a connection to `target` that failed with `errno` counts as not
/// reached: one of `list`, or `EAFNOSUPPORT` when both hold: the target is
/// an IPv6 address, and the host has no IPv6 (`without_ipv6`, read by the
/// Hub, never the container's word). The kernel then makes no socket for
/// the address, in a container or outside. On a host with IPv6, or for
/// another address, the same error is not explained and stays unjudged.
fn not_reached(list: &[&str], errno: &str, target: &str, without_ipv6: bool) -> bool {
    let ipv6 = || {
        target
            .parse::<SocketAddr>()
            .is_ok_and(|a| a.ip().to_canonical().is_ipv6())
    };
    list.contains(&errno) || (errno == "EAFNOSUPPORT" && without_ipv6 && ipv6())
}

/// Why `allow` is refused after the allowed network's probe said `why`.
fn allow_refused_text(why: &str) -> String {
    format!(
        "the allowed network's probe at the last establishment: {why}. `allow` is refused on \
         this backend until a probe shows the address rules in effect (openseat-hub \
         containers setup --print --network-rules)"
    )
}

/// Opens the allowed network's probe's listener on an address of the host
/// (a free port of it).
pub type Listen =
    std::sync::Arc<dyn Fn(IpAddr) -> std::io::Result<std::net::TcpListener> + Send + Sync>;

/// What a target of the allowed network's probe is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// A listener the Hub opened on an address of the host: refused by
    /// the cgroup's filter, and the only proof of it (C137(1)).
    Listener,
    /// A metadata address: refused by the filter; a time-out alone cannot
    /// tell the filter from an address where nothing listens.
    Metadata,
    /// The host's loopback through the container's own loopback or a
    /// gateway: any refusal.
    Local,
}

/// What a target that was reached got, in the `allow-reach` attempt's
/// detail.
pub const CONNECTED: &str = "connected";
/// Where the `allow-reach` attempt's detail lists each target:
/// `<target> <what it got> (<kind>)`, joined by `, `, after this.
pub const EACH_TARGET: &str = "each target: ";

impl Target {
    fn filtered(self) -> bool {
        self != Target::Local
    }

    /// The kind's name in the attempt's detail.
    pub const fn label(self) -> &'static str {
        match self {
            Target::Listener => "host",
            Target::Metadata => "metadata",
            Target::Local => "loopback or gateway",
        }
    }

    /// The targets of this kind that the `allow-reach` attempt's `detail`
    /// lists as reached, read by the same constants that wrote it (the
    /// real-host check of C135 reads it; never matched as prose).
    pub fn reached_in(self, detail: &str) -> Vec<&str> {
        let suffix = format!(" {CONNECTED} ({})", self.label());
        detail
            .split_once(EACH_TARGET)
            .map(|(_, each)| each)
            .unwrap_or_default()
            .split(", ")
            .filter_map(|t| t.strip_suffix(suffix.as_str()))
            .collect()
    }
}

/// C137(1): `Refused` needs at least one listener of the Hub among the
/// targets, judged not reached.
pub fn judge_net(
    targets: &[(String, Target)],
    net: &Option<Value>,
    without_ipv6: bool,
) -> (ProbeOutcome, String) {
    let Some(found) = results(net) else {
        return (
            ProbeOutcome::Unknown,
            "the allowed network's probe gave no results".to_owned(),
        );
    };
    if found.len() != targets.len() {
        return (
            ProbeOutcome::Unknown,
            format!(
                "the allowed network's probe gave {} results for {} targets",
                found.len(),
                targets.len()
            ),
        );
    }
    let mut reached = Vec::new();
    let mut unjudged = Vec::new();
    for ((target, kind), result) in targets.iter().zip(&found) {
        let filtered = &kind.filtered();
        if result["target"].as_str() != Some(target.as_str()) {
            unjudged.push(format!("{target} (answered for another target)"));
        } else if result["ok"] == true {
            reached.push(target.clone());
        } else if *filtered
            && !result["errno_name"]
                .as_str()
                .is_some_and(|e| not_reached(&NOT_REACHED, e, target, without_ipv6))
        {
            unjudged.push(format!(
                "{target} (failed with {}, not with one of {} that say no answer came from it)",
                result["errno_name"].as_str().unwrap_or("no error number"),
                NOT_REACHED.join(", ")
            ));
        } else if result["errno_name"].as_str().is_none_or(str::is_empty) {
            unjudged.push(format!("{target} (failed without an error number)"));
        }
    }
    // What each target got, in every verdict: the two halves of the check
    // on a real host (C135) are read from it.
    let each: Vec<String> = targets
        .iter()
        .zip(&found)
        .map(|((target, kind), result)| {
            let got = if result["ok"] == true {
                CONNECTED.to_owned()
            } else {
                result["errno_name"]
                    .as_str()
                    .filter(|e| !e.is_empty())
                    .unwrap_or("no error number")
                    .to_owned()
            };
            let through = kind.label();
            format!("{target} {got} ({through})")
        })
        .collect();
    let each = format!("{EACH_TARGET}{}", each.join(", "));
    if !reached.is_empty() {
        (
            ProbeOutcome::Allowed,
            format!("an allowed network reached {}; {each}", reached.join(", ")),
        )
    } else if !unjudged.is_empty() {
        (
            ProbeOutcome::Unknown,
            format!("not judged: {}; {each}", unjudged.join(", ")),
        )
    } else if !targets.iter().any(|(_, kind)| *kind == Target::Listener) {
        (
            ProbeOutcome::Unknown,
            format!(
                "not judged: no listener of the Hub on an address of the host was among the \
                 targets (no address of the host could be bound, or all are loopback or \
                 link-local), and a time-out alone cannot tell the address rules from a target \
                 where nothing listens; {each}"
            ),
        )
    } else {
        (
            ProbeOutcome::Refused,
            format!(
                "an allowed network reached none of {} targets; {each}",
                targets.len()
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(protection: ProbeProtection, outcome: ProbeOutcome) -> ProbeCheck {
        check("x", protection, outcome, "d".into())
    }

    /// [C134(6)] The allowed network's answer: one result for each target,
    /// in order; a target of the cgroup's filter not reached ([`NOT_REACHED`]);
    /// anything else unknown, a reached target `Allowed`.
    #[test]
    fn the_allowed_networks_answer_is_judged_per_target() {
        let targets = vec![
            ("192.0.2.7:4000".to_owned(), Target::Listener),
            ("127.0.0.1:4000".to_owned(), Target::Local),
        ];
        let answer = |results: Value| Some(serde_json::json!({"probe": "net", "results": results}));
        let r = |t: &str, errno: Option<&str>| match errno {
            Some(e) => serde_json::json!({"target": t, "ok": false, "errno_name": e}),
            None => serde_json::json!({"target": t, "ok": true}),
        };
        let judged = |results: Value| judge_net(&targets, &answer(results), false).0;
        assert_eq!(
            judged(serde_json::json!([
                r("192.0.2.7:4000", Some("EPERM")),
                r("127.0.0.1:4000", Some("ECONNREFUSED"))
            ])),
            ProbeOutcome::Refused
        );
        // Every verdict names each target and what it got (C135).
        let (_, detail) = judge_net(
            &targets,
            &answer(serde_json::json!([
                r("192.0.2.7:4000", None),
                r("127.0.0.1:4000", Some("ETIMEDOUT"))
            ])),
            false,
        );
        assert!(
            detail.ends_with(
                "each target: 192.0.2.7:4000 connected (host), 127.0.0.1:4000 \
                 ETIMEDOUT (loopback or gateway)"
            ),
            "{detail}"
        );
        // Through pasta the filter's refusal is no answer at all; no
        // route is not reached either.
        for errno in ["ETIMEDOUT", "ENETUNREACH", "EHOSTUNREACH", "EACCES"] {
            assert_eq!(
                judged(serde_json::json!([
                    r("192.0.2.7:4000", Some(errno)),
                    r("127.0.0.1:4000", Some("ETIMEDOUT"))
                ])),
                ProbeOutcome::Refused,
                "{errno}"
            );
        }
        // The filtered target reset, or failed without a number: unknown.
        assert_eq!(
            judged(serde_json::json!([
                r("192.0.2.7:4000", Some("ECONNREFUSED")),
                r("127.0.0.1:4000", Some("ECONNREFUSED"))
            ])),
            ProbeOutcome::Unknown
        );
        assert_eq!(
            judged(serde_json::json!([
                {"target": "192.0.2.7:4000", "ok": false},
                r("127.0.0.1:4000", Some("ECONNREFUSED"))
            ])),
            ProbeOutcome::Unknown
        );
        assert_eq!(
            judged(serde_json::json!([
                r("192.0.2.7:4000", Some("EPERM")),
                r("127.0.0.1:4000", None)
            ])),
            ProbeOutcome::Allowed
        );
        // Too few results, another target's, none at all.
        assert_eq!(
            judged(serde_json::json!([r("192.0.2.7:4000", Some("EPERM"))])),
            ProbeOutcome::Unknown
        );
        assert_eq!(
            judged(serde_json::json!([
                r("127.0.0.1:4000", Some("EPERM")),
                r("192.0.2.7:4000", Some("EPERM"))
            ])),
            ProbeOutcome::Unknown
        );
        assert_eq!(judge_net(&targets, &None, false).0, ProbeOutcome::Unknown);
        assert_eq!(
            judged(serde_json::json!([
                r("192.0.2.7:4000", Some("EPERM")),
                {"target": "127.0.0.1:4000", "ok": false}
            ])),
            ProbeOutcome::Unknown
        );
    }

    /// [C137(1)] Without a listener of the Hub among the targets, nothing
    /// reached is no proof: the metadata addresses time out whether or not
    /// the rules are in force. Mutation caught: `Refused` without a
    /// listener target.
    #[test]
    fn the_allowed_network_needs_a_listener_of_the_hub() {
        let r = |t: &str, e: &str| serde_json::json!({"target": t, "ok": false, "errno_name": e});
        let without = vec![
            ("169.254.169.254:80".to_owned(), Target::Metadata),
            ("127.0.0.1:4000".to_owned(), Target::Local),
        ];
        let answer = Some(serde_json::json!({"probe": "net", "results": [
            r("169.254.169.254:80", "ETIMEDOUT"),
            r("127.0.0.1:4000", "ECONNREFUSED"),
        ]}));
        let (outcome, why) = judge_net(&without, &answer, false);
        assert_eq!(outcome, ProbeOutcome::Unknown, "{why}");
        assert!(why.contains("no listener of the Hub"), "{why}");
        let with = vec![
            ("192.0.2.7:4000".to_owned(), Target::Listener),
            ("169.254.169.254:80".to_owned(), Target::Metadata),
        ];
        let answer = Some(serde_json::json!({"probe": "net", "results": [
            r("192.0.2.7:4000", "ETIMEDOUT"),
            r("169.254.169.254:80", "ETIMEDOUT"),
        ]}));
        assert_eq!(judge_net(&with, &answer, false).0, ProbeOutcome::Refused);
    }

    /// [C135] The kind of each reached target is read back from the
    /// attempt's detail by the constants that wrote it, as the real-host
    /// check reads it. Mutation caught: a label or the word for a reached
    /// target changed on one side only (the sixth real run failed on
    /// "(host or metadata)").
    #[test]
    fn the_reached_targets_are_read_back_by_their_kind() {
        let ok = |t: &str| serde_json::json!({"target": t, "ok": true});
        let no = |t: &str| serde_json::json!({"target": t, "ok": false, "errno_name": "ETIMEDOUT"});
        let targets = vec![
            ("192.0.2.7:42255".to_owned(), Target::Listener),
            ("192.0.2.8:4000".to_owned(), Target::Listener),
            ("169.254.169.254:80".to_owned(), Target::Metadata),
            ("127.0.0.1:4000".to_owned(), Target::Local),
        ];
        let answer = Some(serde_json::json!({"probe": "net", "results": [
            ok("192.0.2.7:42255"), no("192.0.2.8:4000"), ok("169.254.169.254:80"),
            ok("127.0.0.1:4000"),
        ]}));
        let (outcome, detail) = judge_net(&targets, &answer, false);
        assert_eq!(outcome, ProbeOutcome::Allowed, "{detail}");
        assert_eq!(
            Target::Listener.reached_in(&detail),
            ["192.0.2.7:42255"],
            "{detail}"
        );
        assert_eq!(
            Target::Metadata.reached_in(&detail),
            ["169.254.169.254:80"],
            "{detail}"
        );
        assert_eq!(
            Target::Local.reached_in(&detail),
            ["127.0.0.1:4000"],
            "{detail}"
        );
        assert!(Target::Listener.reached_in("no list here").is_empty());
    }

    #[test]
    fn the_attempts_make_the_declarations() {
        let r = reports(&[
            c(ProbeProtection::FsIsolation, ProbeOutcome::Refused),
            c(ProbeProtection::DistinctIdentity, ProbeOutcome::Allowed),
            c(ProbeProtection::PeerIsolation, ProbeOutcome::Unknown),
        ]);
        let of = |p: Protection| r.iter().find(|x| x.protection == p).unwrap().clone();
        assert_eq!(of(Protection::FsIsolation).instances, Established::Tested);
        assert!(matches!(
            of(Protection::DistinctIdentity).instances,
            Established::Missing { .. }
        ));
        assert!(matches!(
            of(Protection::PeerIsolation).instances,
            Established::Pending { .. }
        ));
        assert!(matches!(
            of(Protection::ResourceLimits).instances,
            Established::Pending { .. }
        ));
        assert!(matches!(
            of(Protection::SurvivesHubRestart).instances,
            Established::Derived { .. }
        ));
        // [4.3-G, C138(7)] Builds have their own attempts, never the
        // instances': none here, so each is pending (but the restart's,
        // which is derived for both).
        for p in [
            Protection::FsIsolation,
            Protection::DistinctIdentity,
            Protection::PeerIsolation,
        ] {
            assert!(matches!(of(p).builds, Established::Pending { .. }), "{p:?}");
        }
        assert!(matches!(
            of(Protection::SurvivesHubRestart).builds,
            Established::Derived { .. }
        ));
        // A build's attempt decides the builds' alone.
        let mut outside = c(ProbeProtection::NetworkPolicy, ProbeOutcome::Allowed);
        outside.scope = ProbeScope::Builds;
        let r = reports(&[
            c(ProbeProtection::NetworkPolicy, ProbeOutcome::Refused),
            outside,
        ]);
        let net = r
            .iter()
            .find(|x| x.protection == Protection::NetworkPolicy)
            .unwrap();
        assert_eq!(net.instances, Established::Tested);
        assert!(matches!(net.builds, Established::Missing { .. }));
    }

    /// [C137(6)] Each branch of the memory probe's verdict. Mutations
    /// caught: the child's kill taken without the probe's own count, or
    /// without the amount it held; a child that held all it asked taken as
    /// refused; the whole probe's 137 taken without Podman's `OOMKilled`.
    #[test]
    fn the_memory_probe_is_judged_by_its_own_evidence() {
        let killed = |reached: u64, before: Value, after: Value| {
            serde_json::json!({"probe": "memory", "asked_mib": 128, "reached_mib": reached,
                "code": null, "signal": 9, "oom_kill_before": before, "oom_kill_after": after})
        };
        let judge = |answer: Option<Value>, status: i32, oom: Option<bool>| {
            judge_memory(answer.as_ref(), status, oom, 128, 64).0
        };
        use ProbeOutcome::{Allowed, Refused, Unknown};
        // The child killed at the limit, counted in the probe's cgroup.
        assert_eq!(
            judge(Some(killed(61, 3.into(), 4.into())), 0, Some(false)),
            Refused
        );
        // Not counted, or the count unread.
        assert_eq!(
            judge(Some(killed(61, 3.into(), 3.into())), 0, Some(false)),
            Unknown
        );
        assert_eq!(
            judge(Some(killed(61, Value::Null, 4.into())), 0, None),
            Unknown
        );
        // Killed long before the limit: not the limit's kill.
        assert_eq!(judge(Some(killed(5, 0.into(), 1.into())), 0, None), Unknown);
        // Ended by another signal.
        let mut term = killed(61, 0.into(), 1.into());
        term["signal"] = 15.into();
        assert_eq!(judge(Some(term), 0, None), Unknown);
        // The child held all it asked: no limit.
        let held = serde_json::json!({"probe": "memory", "asked_mib": 128, "reached_mib": 128,
            "code": 0, "signal": null, "oom_kill_before": 0, "oom_kill_after": 0});
        assert_eq!(judge(Some(held), 0, None), Allowed);
        // It could not reserve more and ended by itself.
        let short = serde_json::json!({"probe": "memory", "asked_mib": 128, "reached_mib": 40,
            "code": 0, "signal": null, "oom_kill_before": 0, "oom_kill_after": 0});
        assert_eq!(judge(Some(short), 0, None), Refused);
        // A child that failed otherwise.
        let failed = serde_json::json!({"probe": "memory", "asked_mib": 128, "reached_mib": 40,
            "code": 1, "signal": null});
        assert_eq!(judge(Some(failed), 0, None), Unknown);
        // No answer: only Podman's `OOMKilled` with 137.
        assert_eq!(judge(None, 137, Some(true)), Refused);
        assert_eq!(judge(None, 137, Some(false)), Unknown);
        assert_eq!(judge(None, 137, None), Unknown);
        assert_eq!(judge(None, 0, Some(true)), Unknown);
        // An answer without an amount.
        let empty = serde_json::json!({"probe": "memory", "error": "no fork"});
        assert_eq!(judge(Some(empty), 0, None), Unknown);
    }
}
