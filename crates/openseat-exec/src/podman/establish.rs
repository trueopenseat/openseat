//! Establishing the protections (§3, C83, C92): probe containers, each
//! run as an id of neither range ([`ids::probe_id`]), each answering
//! through a log file of the Hub's that it mounts (`shim probe --out`).
//!
//! | Container | Attempt | Protection |
//! | --- | --- | --- |
//! | `limits` | the open-file and process limits the service gives, read inside and compared with `inspect`; its comparison with the plan proves `containers.conf` was read (the canary) | (the service's limits) |
//! | `userns` | `unshare(0)`: refused only by the kind's filter; `unshare(CLONE_NEWUSER)`: must be `EPERM` | `fs_isolation` |
//! | `open` | the Hub's data directory and the runtime's socket opened: not there | `fs_isolation` |
//! | `image` | a file made in the image's root: read-only | `fs_isolation` |
//! | `ids` | the process's ids are the probe's, its host id none of 0, the Hub's, the runtime's | `distinct_identity` |
//! | `peer` | writing into a runtime directory of another host id that it has mounted | `peer_isolation` |
//! | `cpu` | the cgroup's `cpu.max` is the plan's quota | `resource_limits` |
//! | `alloc` | 128 MiB under a limit of 64 MiB: killed, or refused the memory | `resource_limits` |
//! | `fork` | 64 processes under a limit of 32: fewer started | `resource_limits` |
//! | `links` | without a network, only `lo` | `network_policy` |
//! | `allow` | with an allowed network, the metadata addresses, a listener on every address of the host, and one on its loopback through the container's loopback and each gateway (C120(5)) | `network_policy`, and `allow` on this backend |
//!
//! `survives_hub_restart` is derived: the containers are the runtime
//! user's, under its manager, and the Hub is not their parent. Builds'
//! protections stay `Pending` until builds exist (4.3-G).
//!
//! An allowed network that reaches anything makes `network_policy`
//! `Missing` (item 8 of section 12 of the review of 4.3-E's fixes) and
//! the kind refuse `allow` (C92): `deny` keeps working, and the backend's
//! `require` decides whether anything starts on it.

use crate::backend::{Established, Protection, ProtectionReport};
use crate::podman::api::{ApiError, Client, ContainerInspect, Info};
use crate::podman::drift::{self, ServiceLimits};
use crate::podman::maint::MaintImage;
use crate::podman::spec::{ContainerPlan, HUB_LABEL, Limits, Mount, Net, Role};
use crate::podman::{ids, rundir};
use openseat_types::config::Protection as ProbeProtection;
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope};
use openseat_types::podman::{DATA_ROOT, METADATA_ADDRESSES, RUN_ROOT, Trees};
use serde_json::Value;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long one probe container may run.
pub const PROBE_LIMIT: Duration = Duration::from_secs(60);

/// What a probe container is given: small, and enough for the shim.
pub const PROBE_LIMITS: Limits = Limits {
    memory_bytes: 64 << 20,
    cpu_quota: 50_000,
    pids: 32,
};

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
    pub setup: bool,
    /// The host's addresses, for the allowed network's probe.
    pub addresses: Vec<IpAddr>,
    /// Paths of the host a container must not see: the Hub's data
    /// directory and the runtime's socket.
    pub hidden: Vec<PathBuf>,
    /// `/proc/net/route`, for the gateways.
    pub route: PathBuf,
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
    peer: Option<String>,
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = rundir::remove(&self.trees.run_i, &self.name);
        if let Some(peer) = &self.peer {
            let _ = rundir::remove(&self.trees.run_i, peer);
        }
        let _ = std::fs::remove_file(self.trees.logs.join(format!("{}.log", self.name)));
    }
}

impl Probing<'_> {
    fn host_id(&self, id: u32) -> Option<u32> {
        ids::host_id(&self.info.host.id_mappings.uidmap, id)
    }

    /// The plan of one probe container, with its runtime directory and
    /// log made; `peer` also makes a runtime directory of another host id
    /// and mounts it.
    fn plan(
        &self,
        mode: &[String],
        network: Net,
        peer: bool,
    ) -> Result<(ContainerPlan, Place), Undecided> {
        let host = self
            .host_id(self.probe_id)
            .ok_or_else(|| Undecided::Failed("the probe's id is outside the mapping".into()))?;
        let name = format!("openseat-probe-{}", hex_name());
        let mut place = Place {
            trees: self.trees.clone(),
            name: name.clone(),
            peer: None,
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
        if peer {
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
            mounts.push(same(&format!("{RUN_ROOT}/i/{peer_name}"), true));
            place.peer = Some(peer_name);
        }
        let mut shim_args = vec!["probe".to_owned(), "--out".to_owned(), log_in];
        shim_args.extend(mode.iter().cloned());
        let plan = ContainerPlan {
            role: Role::Probe,
            name,
            image_id: self.image.id.clone(),
            user: (self.probe_id, self.probe_id),
            work_dir: PathBuf::from("/"),
            image_env: self.image.env.clone(),
            mounts,
            tmp_bytes: 1 << 20,
            limits: PROBE_LIMITS,
            network,
            labels: BTreeMap::from([(HUB_LABEL.to_owned(), self.hub_label.to_owned())]),
            shim_args,
            stop_timeout: Duration::from_secs(5),
            capabilities: Vec::new(),
        };
        Ok((plan, place))
    }

    /// Runs one probe and returns its answer. `service` `None`: the first
    /// probe, which takes the service's limits from its own inspect.
    async fn run(
        &self,
        mode: &[&str],
        network: Net,
        peer: bool,
        service: Option<ServiceLimits>,
    ) -> Result<(Value, ServiceLimits, Option<String>), Undecided> {
        let (answer, service, peer_dir, _) = self.run_status(mode, network, peer, service).await?;
        let answer = answer
            .ok_or_else(|| Undecided::Failed(format!("the probe `{}` gave no answer", mode[0])))?;
        Ok((answer, service, peer_dir))
    }

    /// [`Probing::run`], with no answer kept as `None` and the exit
    /// status Podman gave: a probe the kernel ends for memory writes none.
    async fn run_status(
        &self,
        mode: &[&str],
        network: Net,
        peer: bool,
        service: Option<ServiceLimits>,
    ) -> Result<(Option<Value>, ServiceLimits, Option<String>, i32), Undecided> {
        let mode: Vec<String> = mode.iter().map(|s| (*s).to_owned()).collect();
        let (plan, place) = self.plan(&mode, network, peer)?;
        let peer_dir = place.peer.as_ref().map(|p| format!("{RUN_ROOT}/i/{p}"));
        let mut plan = plan;
        if let Some(dir) = &peer_dir {
            plan.shim_args.push(dir.clone());
        }
        let (service, status) =
            run_once(self.client, &plan, self.info, service, self.setup).await?;
        let text = std::fs::read_to_string(self.trees.logs.join(format!("{}.log", place.name)))
            .map_err(|e| Undecided::Failed(format!("cannot read the probe's answer: {e}")))?;
        let answer = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["probe"] == mode[0].as_str());
        Ok((answer, service, peer_dir, status))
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
/// waited for and deleted. Returns the service's limits it was compared
/// with, and the exit status Podman gave.
pub async fn run_once(
    client: &Client,
    plan: &ContainerPlan,
    info: &Info,
    service: Option<ServiceLimits>,
    setup: bool,
) -> Result<(ServiceLimits, i32), Undecided> {
    let api = |e: ApiError| match e {
        ApiError::Unavailable(_) | ApiError::Timeout { .. } => {
            Undecided::Unavailable(e.to_string())
        }
        e => Undecided::Failed(e.to_string()),
    };
    let created = client.create(plan).await.map_err(api)?;
    let id = created.id;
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
            let shown: Vec<String> = differences.iter().map(ToString::to_string).collect();
            return Err(Undecided::Refused(format!(
                "the runtime made the probe container other than asked: {}",
                shown.join("; ")
            )));
        }
        client.start(&id).await.map_err(api)?;
        let status = client.wait(&id, PROBE_LIMIT).await.map_err(api)?;
        Ok((service, status))
    }
    .await;
    // Deleted however it went; one that cannot be is found again by its
    // labels at the next housekeeping.
    let _ = client.delete(&id).await;
    outcome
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
        None => (ProbeOutcome::NotAttempted, "no result".into()),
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
/// could not be judged or made, and none at all `Pending`.
pub fn reports(attempts: &[ProbeCheck]) -> Vec<ProtectionReport> {
    let builds = Established::pending("builds run on this kind from piece 4.3-G on");
    Protection::ALL
        .into_iter()
        .map(|protection| {
            let mine: Vec<&ProbeCheck> = attempts
                .iter()
                .filter(|c| c.protection.as_str() == protection.as_str())
                .collect();
            let instances = if protection == Protection::SurvivesHubRestart {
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
            };
            ProtectionReport {
                protection,
                instances,
                builds: builds.clone(),
            }
        })
        .collect()
}

/// Every protection pending, with `why`.
pub fn pending(why: &str) -> Vec<ProtectionReport> {
    Protection::ALL
        .into_iter()
        .map(|protection| ProtectionReport {
            protection,
            instances: Established::pending(why),
            builds: Established::pending(why),
        })
        .collect()
}

/// The service's limits: the first probe reads them inside and compares
/// them with what Podman reports in its inspect. Run at every
/// establishment that probes; when the record is taken,
/// [`service_limits_unstarted`] reads them without starting anything. The
/// comparison of every later container needs them.
pub async fn service_limits(p: &Probing<'_>) -> Result<ServiceLimits, Undecided> {
    let (limits, service, _) = p.run(&["limits"], Net::None, false, None).await?;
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

/// The service's limits when the record is taken (C83: a Hub start with
/// nothing changed launches no probe container): a probe container is
/// made, initialised, inspected, compared with its plan and deleted, and
/// never started. The limits inside were compared with these at the
/// establishment that made the record.
pub async fn service_limits_unstarted(p: &Probing<'_>) -> Result<ServiceLimits, Undecided> {
    let api = |e: ApiError| match e {
        ApiError::Unavailable(_) | ApiError::Timeout { .. } => {
            Undecided::Unavailable(e.to_string())
        }
        e => Undecided::Failed(e.to_string()),
    };
    let (plan, _place) = p.plan(&["limits".to_owned()], Net::None, false)?;
    let created = p.client.create(&plan).await.map_err(api)?;
    let id = created.id;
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
            let shown: Vec<String> = differences.iter().map(ToString::to_string).collect();
            return Err(Undecided::Refused(format!(
                "the runtime made the container other than asked: {}",
                shown.join("; ")
            )));
        }
        Ok(service)
    }
    .await;
    let _ = p.client.delete(&id).await;
    outcome
}

/// Runs every probe (the table of the module), with the service's limits
/// [`service_limits`] found.
pub async fn establish(p: &Probing<'_>, service: ServiceLimits) -> Result<Found, Undecided> {
    let mut attempts = Vec::new();
    let found_service = service;
    let service = Some(service);
    // fs_isolation: no user namespace, and the kind's filter applies.
    let (userns, ..) = p.run(&["userns"], Net::None, false, service).await?;
    let results = userns["results"].as_array().cloned().unwrap_or_default();
    let (outcome, detail) = attempt(results.first(), &["EPERM"]);
    attempts.push(check(
        "seccomp-filter",
        ProbeProtection::FsIsolation,
        outcome,
        format!("unshare(0) {detail}: only the kind's filter refuses it"),
    ));
    let (outcome, detail) = attempt(results.get(1), &["EPERM"]);
    attempts.push(check(
        "user-namespace",
        ProbeProtection::FsIsolation,
        outcome,
        format!("unshare(CLONE_NEWUSER) {detail}"),
    ));
    // fs_isolation: the Hub's paths are not there, the image is read-only.
    if !p.hidden.is_empty() {
        let mut mode = vec!["open"];
        let shown: Vec<String> = p.hidden.iter().map(|h| h.display().to_string()).collect();
        mode.extend(shown.iter().map(String::as_str));
        let (opened, ..) = p.run(&mode, Net::None, false, service).await?;
        let results = opened["results"].as_array().cloned().unwrap_or_default();
        for (i, path) in shown.iter().enumerate() {
            let (outcome, detail) = attempt(results.get(i), &["ENOENT", "EACCES", "EPERM"]);
            attempts.push(check(
                &format!("open-{}", i + 1),
                ProbeProtection::FsIsolation,
                outcome,
                format!("opening the host's {path} {detail}"),
            ));
        }
    }
    let (image, ..) = p.run(&["write", "/"], Net::None, false, service).await?;
    let results = image["results"].as_array().cloned().unwrap_or_default();
    let (outcome, detail) = attempt(results.first(), &["EROFS", "EACCES"]);
    attempts.push(check(
        "write-image",
        ProbeProtection::FsIsolation,
        outcome,
        format!("writing into the image's root {detail}"),
    ));
    // distinct_identity: its own id, mapped to none of the host's own.
    let (found, ..) = p.run(&["ids", "/"], Net::None, false, service).await?;
    let uid = found["uid"].as_u64().and_then(|u| u32::try_from(u).ok());
    let host = p.host_id(p.probe_id);
    let outcome = match (uid, host) {
        (Some(uid), Some(host))
            if uid == p.probe_id && ![0, p.hub_uid, p.runtime_uid].contains(&host) =>
        {
            (
                ProbeOutcome::Refused,
                format!("it ran as {uid}, host id {host}"),
            )
        }
        (Some(uid), _) => (
            ProbeOutcome::Allowed,
            format!("it ran as {uid}, not as {} of its own", p.probe_id),
        ),
        (None, _) => (ProbeOutcome::Unknown, format!("no id in {found}")),
    };
    attempts.push(check(
        "own-id",
        ProbeProtection::DistinctIdentity,
        outcome.0,
        outcome.1,
    ));
    // peer_isolation: another host id's runtime directory, mounted.
    let (written, ..) = p.run(&["write"], Net::None, true, service).await?;
    let results = written["results"].as_array().cloned().unwrap_or_default();
    let (outcome, detail) = attempt(results.first(), &["EACCES", "EPERM"]);
    attempts.push(check(
        "write-other-space",
        ProbeProtection::PeerIsolation,
        outcome,
        format!("writing into another space's runtime directory {detail}"),
    ));
    // resource_limits: the quota is the plan's.
    let (cpu, ..) = p.run(&["cpu"], Net::None, false, service).await?;
    let wanted = format!(
        "{} {}",
        PROBE_LIMITS.cpu_quota,
        crate::podman::spec::CPU_PERIOD
    );
    let outcome = match cpu["cpu_max"].as_str() {
        Some(max) if max.trim() == wanted => {
            (ProbeOutcome::Refused, format!("cpu.max is {wanted}"))
        }
        Some(max) => (
            ProbeOutcome::Allowed,
            format!("cpu.max is `{}`, not `{wanted}`", max.trim()),
        ),
        None => (
            ProbeOutcome::Allowed,
            format!(
                "the cgroup has no CPU limit ({}): is the controller delegated to the runtime \
                 user's manager (the set-up's `Delegate=` drop-in)?",
                cpu["error"].as_str().unwrap_or("no answer")
            ),
        ),
    };
    attempts.push(check(
        "cpu-quota",
        ProbeProtection::ResourceLimits,
        outcome.0,
        outcome.1,
    ));
    // resource_limits: memory beyond the limit, processes beyond theirs.
    let asked_mib = (PROBE_LIMITS.memory_bytes >> 20) * 2;
    let (alloc, _, _, status) = p
        .run_status(
            &["alloc", &asked_mib.to_string()],
            Net::None,
            false,
            service,
        )
        .await?;
    let outcome = match alloc.as_ref().map(|a| a["reached_mib"].as_u64()) {
        None => (
            ProbeOutcome::Refused,
            format!("ended with status {status} before it held {asked_mib} MiB"),
        ),
        Some(Some(reached)) if reached < asked_mib => (
            ProbeOutcome::Refused,
            format!("held {reached} MiB of {asked_mib}"),
        ),
        Some(Some(reached)) => (ProbeOutcome::Allowed, format!("held {reached} MiB")),
        Some(None) => (ProbeOutcome::Unknown, "no amount in its answer".to_owned()),
    };
    attempts.push(check(
        "memory-limit",
        ProbeProtection::ResourceLimits,
        outcome.0,
        outcome.1,
    ));
    let asked = PROBE_LIMITS.pids * 2;
    let (forked, ..) = p
        .run(&["fork", &asked.to_string()], Net::None, false, service)
        .await?;
    let outcome = match forked["started"].as_u64() {
        Some(started) if started < asked => (
            ProbeOutcome::Refused,
            format!("started {started} of {asked} processes"),
        ),
        Some(started) => (
            ProbeOutcome::Allowed,
            format!("started {started} processes"),
        ),
        None => (ProbeOutcome::Unknown, format!("no count in {forked}")),
    };
    attempts.push(check(
        "process-limit",
        ProbeProtection::ResourceLimits,
        outcome.0,
        outcome.1,
    ));
    // network_policy: no interface but loopback.
    let (links, ..) = p.run(&["links"], Net::None, false, service).await?;
    let names: Vec<&str> = links["links"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let outcome = if names == ["lo"] {
        (ProbeOutcome::Refused, "only `lo`".to_owned())
    } else if links["links"].is_array() {
        (
            ProbeOutcome::Allowed,
            format!("interfaces {}", names.join(", ")),
        )
    } else {
        (ProbeOutcome::Unknown, format!("no list in {links}"))
    };
    attempts.push(check(
        "deny-interfaces",
        ProbeProtection::NetworkPolicy,
        outcome.0,
        outcome.1,
    ));
    // The allowed network: nothing of the host's, no metadata address.
    let listeners: Vec<std::net::TcpListener> = p
        .addresses
        .iter()
        .filter(|a| !a.is_loopback() && !a.is_unspecified())
        .filter(|a| match a {
            IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
            IpAddr::V4(_) => true,
        })
        .filter_map(|a| std::net::TcpListener::bind(SocketAddr::new(*a, 0)).ok())
        .collect();
    let mut targets: Vec<String> = listeners
        .iter()
        .filter_map(|l| l.local_addr().ok())
        .map(|a| a.to_string())
        .collect();
    // C120(5): a listener on the host's loopback, tried through the
    // container's own loopback and through each gateway's address.
    let loopback = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).ok();
    if let Some(port) = loopback
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
    {
        targets.push(SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), port).to_string());
        let route = std::fs::read_to_string(&p.route).unwrap_or_default();
        for gateway in crate::podman::host::default_gateways(&route) {
            targets.push(SocketAddr::new(gateway.into(), port).to_string());
        }
    }
    for m in METADATA_ADDRESSES {
        if let Ok(a) = m.parse::<IpAddr>() {
            targets.push(SocketAddr::new(a, 80).to_string());
        }
    }
    let mut mode = vec!["net"];
    mode.extend(targets.iter().map(String::as_str));
    let (net, ..) = p.run(&mode, Net::Pasta, false, service).await?;
    let reached: Vec<String> = net["results"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|r| r["ok"] == true)
                .filter_map(|r| r["target"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    drop(listeners);
    drop(loopback);
    // A reached target makes `network_policy` missing too (section 12 of
    // the review of 4.3-E's fixes, item 8).
    let (outcome, detail) = if reached.is_empty() {
        (
            ProbeOutcome::Refused,
            format!(
                "an allowed network reached none of {} targets",
                targets.len()
            ),
        )
    } else {
        (
            ProbeOutcome::Allowed,
            format!("an allowed network reached {}", reached.join(", ")),
        )
    };
    attempts.push(check(
        "allow-reach",
        ProbeProtection::NetworkPolicy,
        outcome,
        detail,
    ));
    let allow_refused = (!reached.is_empty()).then(|| {
        format!(
            "an allowed network reached {} at the last establishment: the address rules are \
             not in effect; `allow` is refused on this backend until they are (openseat-hub \
             containers setup --print --network-rules)",
            reached.join(", ")
        )
    });
    Ok(Found {
        reports: reports(&attempts),
        attempts,
        service: found_service,
        allow_refused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(protection: ProbeProtection, outcome: ProbeOutcome) -> ProbeCheck {
        check("x", protection, outcome, "d".into())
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
        assert!(
            r.iter()
                .all(|x| matches!(x.builds, Established::Pending { .. }))
        );
    }
}
