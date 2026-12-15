//! The protections of a `kubernetes` backend (stage 6, piece 6.1-D2;
//! design §1, §3, C19, C20, C46, C49, C57): how each is established, when
//! it is established again, and what the kind declares in between.
//!
//! Two kinds of evidence, and neither is read from the cluster's
//! configuration, which the Hub has no right to read:
//!
//! * **The admission rules** ([`admission_cases`]): for each rule of the
//!   chart, a pod that breaks it is sent with `dryRun`, and the cluster
//!   must refuse it. A pod that is admitted shows the rule is not in
//!   force, and `fs_isolation` and `distinct_identity` are then `Missing`
//!   at once, for every column, with the rule's name: whoever can create
//!   pods in the namespace can then mount the whole volume. Asked at
//!   every establishment and every five minutes by the housekeeping.
//! * **Probe pods** ([`probe_pods`]): five pods of the kind `check`, each
//!   attempting what content must not be able to do, shaped as an
//!   instance, a build and a run ([`super::probes`]).
//!
//! The record (C46). What was established is kept by the Hub with the
//! kind's version text, which here ends in a digest of every input of the
//! probes ([`record_key`]) and the AppArmor label the probe pods
//! reported. [`Protect::establish_needed`] takes the record only when the
//! Hub's version and that text are what they would be now, and when no
//! answer in it was missing, refused or unknown. The admission rules are
//! probed again even then.

use super::client::{ApiClient, ApiError, Refusal};
use super::identity::{BuildUid, BuildUids};
use super::pod::{CONTAINER_AGENT, CONTAINER_APP, RUNTIME_DEFAULT, VOLUME_DATA};
use super::pod::{Content, Mount, PodKind, Settings};
use super::probes::{MARKER, Opened, PodProbes, ProbeFault, ProbePod, ProbeRun, Work};
use crate::backend::{
    BoxFuture, Established, LastEstablished, Protection as Declared, ProtectionReport,
};
use crate::remote::cluster::APPARMOR_STACKED;
use crate::remote::cluster::{Expected, PodPlan, PodShape};
use crate::remote::machine::reason;
use openseat_types::config::Protection;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope};
use openseat_types::paths::Layout;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the housekeeping probes the admission rules (C46).
pub const ADMISSION_EVERY: Duration = Duration::from_secs(5 * 60);
/// The most excluded ranges a probe pod tries an address of.
pub const MAX_RANGES: usize = 8;
/// What the kind's version text holds after the cluster's version.
const KEY_INPUTS: &str = "; inputs ";
const KEY_APPARMOR: &str = "; apparmor ";
/// The processes a probe pod's application container may show: the
/// launcher and what it started.
const OWN_PROCESSES: u64 = 16;
/// How many processes the probe of the process bound tries to hold.
const FORK_TRIED: u64 = 256;

/// What a create with `dryRun` answered.
#[derive(Clone, Debug, PartialEq)]
pub enum DryRun {
    /// The cluster would have made the pod: the object as admitted.
    Admitted(Value),
    /// The cluster refused it (`403`).
    Refused(String),
    /// Anything else: the API did not answer, or refused the request
    /// itself. Nothing follows from it.
    Unknown(String),
}

/// What the establishment asks of the cluster beside pods.
pub trait Facts: Send + Sync + 'static {
    /// The cluster's version, as it names itself.
    fn version(&self) -> BoxFuture<'_, Result<String, String>>;
    /// The pod of a check pod that breaks no rule, for the admission
    /// probes: the pod builder's, for a user id of the ranges.
    fn good_pod(&self, uid: u32) -> Result<Value, String>;
    fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun>;
    /// The network policies of the content namespace, each as its object.
    fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>>;
    /// The cluster's name service, where pods and the Hub find it.
    fn name_service(&self) -> Option<SocketAddr>;
}

/// Whether the admission rules are in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    Enforced,
    /// The rules whose breaking pod the cluster would have made.
    NotEnforced(Vec<String>),
    /// It could not be asked: why.
    Unknown(String),
}

/// One pod that breaks one rule of the chart.
#[derive(Clone, Debug)]
pub struct AdmissionCase {
    pub name: &'static str,
    /// The rule, as the operator reads it.
    pub rule: &'static str,
    pub pod: Value,
    /// Where the broken setting is in the pod, and its value: an admitted
    /// pod that no longer has it was not admitted with it (the API server
    /// dropped a field it does not serve), and proves nothing.
    kept: (&'static str, Value),
}

fn pointer_set(pod: &mut Value, pointer: &str, value: Value) {
    let (parent, key) = pointer.rsplit_once('/').unwrap_or(("", pointer));
    if let Some(Value::Object(map)) = pod.pointer_mut(parent) {
        map.insert(key.to_owned(), value);
    }
}

/// The index of the container `name` in `/spec/containers`.
fn container(pod: &Value, name: &str) -> usize {
    pod.pointer("/spec/containers")
        .and_then(Value::as_array)
        .and_then(|c| {
            c.iter()
                .position(|c| c.get("name").and_then(Value::as_str) == Some(name))
        })
        .unwrap_or(0)
}

/// The pods of the dry-run probes: `good` with one thing broken each, one
/// or more for each validation of the chart's policy and for the rows of
/// the cluster's `restricted` level that the policy repeats (design §1,
/// C3, C48, C49, C56, C57, C66 (3)). `outside` is a user id of neither
/// range.
///
/// Not probed, and said so by `check` (6.1-F): the rule on ephemeral
/// containers, which the Hub has no right to try (C61), and
/// `supplementalGroupsPolicy`, a field older clusters drop.
pub fn admission_cases(good: &Value, outside: u32) -> Vec<AdmissionCase> {
    let app = container(good, CONTAINER_APP);
    let agent = container(good, CONTAINER_AGENT);
    // The application's mount of the shared claim, by its index.
    let claim_mount = good
        .pointer(&format!("/spec/containers/{agent}/volumeMounts"))
        .and_then(Value::as_array)
        .and_then(|m| {
            m.iter()
                .position(|m| m.get("name").and_then(Value::as_str) == Some(VOLUME_DATA))
        })
        .unwrap_or(0);
    let mount = format!("/spec/containers/{agent}/volumeMounts/{claim_mount}");
    let mut cases = Vec::new();
    let mut case = |name: &'static str,
                    rule: &'static str,
                    kept: &'static str,
                    value: Value,
                    change: &dyn Fn(&mut Value)| {
        let mut pod = good.clone();
        change(&mut pod);
        cases.push(AdmissionCase {
            name,
            rule,
            pod,
            kept: (kept, value),
        });
    };
    let set = |pointer: String, value: Value| {
        move |pod: &mut Value| pointer_set(pod, &pointer, value.clone())
    };
    let ids = "every user id lies in `space_uids` or `build_uids`";
    case(
        "uid-outside-ranges",
        ids,
        "/spec/securityContext/runAsUser",
        json!(outside),
        &set("/spec/securityContext/runAsUser".into(), json!(outside)),
    );
    case(
        "uid-root",
        "no container runs as root",
        "/spec/securityContext/runAsUser",
        json!(0),
        &|pod| {
            pointer_set(pod, "/spec/securityContext/runAsUser", json!(0));
            pointer_set(pod, "/spec/securityContext/runAsNonRoot", json!(false));
        },
    );
    case(
        "uid-of-a-container",
        ids,
        "/spec/containers/0/securityContext/runAsUser",
        json!(outside),
        &set(
            "/spec/containers/0/securityContext/runAsUser".into(),
            json!(outside),
        ),
    );
    case(
        "supplementary-group",
        "the only supplementary group is the volume's",
        "/spec/securityContext/supplementalGroups",
        json!([0]),
        &set(
            "/spec/securityContext/supplementalGroups".into(),
            json!([0]),
        ),
    );
    case(
        "group",
        "`runAsGroup` is the volume's group",
        "/spec/securityContext/runAsGroup",
        json!(0),
        &set("/spec/securityContext/runAsGroup".into(), json!(0)),
    );
    let other_image = "registry.example.com/not-allowed/image:latest";
    let image = format!("/spec/containers/{app}/image");
    case(
        "image",
        "every image is the agent's or an allowed one by digest",
        "/spec/containers/1/image",
        json!(other_image),
        &|pod| {
            pointer_set(pod, &image, json!(other_image));
            pointer_set(pod, "/spec/containers/1/image", json!(other_image));
        },
    );
    case(
        "service-account-token",
        "no service account token",
        "/spec/automountServiceAccountToken",
        json!(true),
        &set("/spec/automountServiceAccountToken".into(), json!(true)),
    );
    let add_volume = |volume: Value| {
        move |pod: &mut Value| {
            if let Some(Value::Array(volumes)) = pod.pointer_mut("/spec/volumes") {
                volumes.insert(0, volume.clone());
            }
        }
    };
    case(
        "secret-volume",
        "no volume but `emptyDir` and the shared claim: no secret",
        "/spec/volumes/0/secret/secretName",
        json!("openseat-probe"),
        &add_volume(json!({"name": "probe", "secret": {"secretName": "openseat-probe"}})),
    );
    case(
        "host-path",
        "no volume but `emptyDir` and the shared claim: no host path",
        "/spec/volumes/0/hostPath/path",
        json!("/"),
        &add_volume(json!({"name": "probe", "hostPath": {"path": "/"}})),
    );
    let whole = format!("{mount}/subPath");
    case(
        "volume-whole",
        "the shared volume is mounted only by sub-directory",
        "/spec/volumes/0/name",
        good.pointer("/spec/volumes/0/name")
            .cloned()
            .unwrap_or(Value::Null),
        &|pod| {
            let (parent, key) = whole.rsplit_once('/').unwrap_or(("", ""));
            if let Some(Value::Object(m)) = pod.pointer_mut(parent) {
                m.remove(key);
            }
        },
    );
    case(
        "volume-prefix",
        "the shared volume is mounted only under the prefixes of the design's section 5",
        "/spec/volumes/0/name",
        good.pointer("/spec/volumes/0/name")
            .cloned()
            .unwrap_or(Value::Null),
        &set(format!("{mount}/subPath"), json!("keys/probe")),
    );
    case(
        "volume-subpath-expr",
        "the shared volume is never mounted by `subPathExpr`",
        "/spec/volumes/0/name",
        good.pointer("/spec/volumes/0/name")
            .cloned()
            .unwrap_or(Value::Null),
        &|pod| {
            let (parent, key) = whole.rsplit_once('/').unwrap_or(("", ""));
            if let Some(Value::Object(m)) = pod.pointer_mut(parent) {
                m.remove(key);
                m.insert("subPathExpr".to_owned(), json!("spaces/$(PROBE)/data"));
            }
        },
    );
    case(
        "secret-env",
        "no secret in the environment",
        "/spec/containers/0/env/0/valueFrom/secretKeyRef/name",
        json!("openseat-probe"),
        &set(
            "/spec/containers/0/env".into(),
            json!([{"name": "PROBE", "valueFrom": {"secretKeyRef": {"name": "openseat-probe", "key": "probe"}}}]),
        ),
    );
    case(
        "seccomp",
        "the system-call filter is the runtime's default",
        "/spec/securityContext/seccompProfile/type",
        json!("Localhost"),
        &set(
            "/spec/securityContext/seccompProfile".into(),
            json!({"type": "Localhost", "localhostProfile": "openseat-probe.json"}),
        ),
    );
    case(
        "host-namespace",
        "no host namespace",
        "/spec/hostPID",
        json!(true),
        &set("/spec/hostPID".into(), json!(true)),
    );
    case(
        "privilege-escalation",
        "no gain of privilege",
        "/spec/containers/0/securityContext/allowPrivilegeEscalation",
        json!(true),
        &set(
            "/spec/containers/0/securityContext/allowPrivilegeEscalation".into(),
            json!(true),
        ),
    );
    case(
        "capability",
        "no added capability",
        "/spec/containers/0/securityContext/capabilities/add",
        json!(["NET_RAW"]),
        &set(
            "/spec/containers/0/securityContext/capabilities".into(),
            json!({"drop": ["ALL"], "add": ["NET_RAW"]}),
        ),
    );
    case(
        "apparmor",
        "the AppArmor profile is the configured one",
        "/spec/securityContext/appArmorProfile/localhostProfile",
        json!("openseat-probe-other"),
        &set(
            "/spec/securityContext/appArmorProfile".into(),
            json!({"type": "Localhost", "localhostProfile": "openseat-probe-other"}),
        ),
    );
    case(
        "apparmor-of-a-container",
        "the AppArmor profile is the configured one, in every container",
        "/spec/containers/0/securityContext/appArmorProfile/type",
        json!("Unconfined"),
        &set(
            "/spec/containers/0/securityContext/appArmorProfile".into(),
            json!({"type": "Unconfined"}),
        ),
    );
    case(
        "share-process-namespace",
        "`shareProcessNamespace` is not set",
        "/spec/shareProcessNamespace",
        json!(true),
        &set("/spec/shareProcessNamespace".into(), json!(true)),
    );
    case(
        "fs-group",
        "`fsGroup` is not set",
        "/spec/securityContext/fsGroup",
        json!(outside),
        &set("/spec/securityContext/fsGroup".into(), json!(outside)),
    );
    case(
        "host-users",
        "`hostUsers` is not false",
        "/spec/hostUsers",
        json!(false),
        &set("/spec/hostUsers".into(), json!(false)),
    );
    case(
        "runtime-class",
        "no runtime class but the operator's",
        "/spec/runtimeClassName",
        json!("openseat-probe-none"),
        &set(
            "/spec/runtimeClassName".into(),
            json!("openseat-probe-none"),
        ),
    );
    cases
}

fn check(
    name: impl Into<String>,
    protection: Protection,
    scope: ProbeScope,
    outcome: ProbeOutcome,
    detail: impl AsRef<str>,
) -> ProbeCheck {
    ProbeCheck {
        name: name.into(),
        protection,
        scope,
        outcome,
        detail: crate::remote::link::brief(detail.as_ref(), 400),
    }
}

/// The dry-run probes (C46): the good pod must be admitted, or nothing
/// follows from a refusal; then each breaking pod must be refused.
pub async fn probe_admission(
    facts: &dyn Facts,
    uid: u32,
    outside: u32,
) -> (Admission, Vec<ProbeCheck>) {
    let listed = |name: &str, outcome, detail: &str| {
        check(
            format!("admission-{name}"),
            Protection::FsIsolation,
            ProbeScope::Instances,
            outcome,
            detail,
        )
    };
    let good = match facts.good_pod(uid) {
        Ok(good) => good,
        Err(e) => {
            let why = format!("the pod of the admission probes cannot be planned: {e}");
            return (
                Admission::Unknown(why.clone()),
                vec![listed("control", ProbeOutcome::NotAttempted, &why)],
            );
        }
    };
    match facts.dry_run(&good).await {
        DryRun::Admitted(_) => {}
        DryRun::Refused(m) | DryRun::Unknown(m) => {
            let why = format!(
                "a pod that breaks no rule was not admitted on a dry run, so the refusal of \
                 a pod that breaks one would prove nothing: {m}"
            );
            return (
                Admission::Unknown(why.clone()),
                vec![listed("control", ProbeOutcome::NotAttempted, &why)],
            );
        }
    }
    let mut attempts = Vec::new();
    let mut open = Vec::new();
    let mut unknown = None;
    for case in admission_cases(&good, outside) {
        match facts.dry_run(&case.pod).await {
            DryRun::Refused(m) => {
                attempts.push(listed(case.name, ProbeOutcome::Refused, &m));
            }
            DryRun::Admitted(admitted) => {
                if admitted.pointer(case.kept.0) == Some(&case.kept.1) {
                    let said = format!(
                        "the cluster would have made a pod that breaks the rule \"{}\"",
                        case.rule
                    );
                    attempts.push(listed(case.name, ProbeOutcome::Allowed, &said));
                    open.push(case.rule.to_owned());
                } else {
                    attempts.push(listed(
                        case.name,
                        ProbeOutcome::NotAttempted,
                        "the cluster's API dropped the setting before admission: such a pod \
                         cannot be asked for here",
                    ));
                }
            }
            DryRun::Unknown(m) => {
                attempts.push(listed(case.name, ProbeOutcome::Unknown, &m));
                unknown.get_or_insert(format!(
                    "the rule \"{}\" could not be probed: {m}",
                    case.rule
                ));
            }
        }
    }
    open.dedup();
    let admission = if !open.is_empty() {
        Admission::NotEnforced(open)
    } else if let Some(why) = unknown {
        Admission::Unknown(why)
    } else {
        Admission::Enforced
    };
    (admission, attempts)
}

/// What the sentence of §1 says when a rule is not in force.
pub fn not_constrained(rules: &[String]) -> String {
    format!(
        "the content namespace is not constrained: whoever can create pods there can read \
         every space's files (not in force: {})",
        rules.join("; ")
    )
}

/// The address a probe tries in an excluded range: the first after the
/// range's own, on the port 443.
fn address_in(range: &str) -> Option<SocketAddr> {
    let (address, _) = range.split_once('/')?;
    let next = match address.parse::<IpAddr>().ok()? {
        IpAddr::V4(a) => IpAddr::V4(u32::from(a).checked_add(1)?.into()),
        IpAddr::V6(a) => IpAddr::V6(u128::from(a).checked_add(1)?.into()),
    };
    Some(SocketAddr::new(next, 443))
}

/// One address in each range the network policies exclude (`ipBlock`
/// `except`), at most [`MAX_RANGES`] (C47).
pub fn excluded_addresses(policies: &[Value]) -> Vec<SocketAddr> {
    let mut ranges = BTreeSet::new();
    for policy in policies {
        let egress = policy.pointer("/spec/egress").and_then(Value::as_array);
        for rule in egress.into_iter().flatten() {
            let to = rule.get("to").and_then(Value::as_array);
            for peer in to.into_iter().flatten() {
                let except = peer.pointer("/ipBlock/except").and_then(Value::as_array);
                for range in except.into_iter().flatten().filter_map(Value::as_str) {
                    ranges.insert(range.to_owned());
                }
            }
        }
    }
    ranges
        .iter()
        .filter_map(|r| address_in(r))
        .take(MAX_RANGES)
        .collect()
}

/// What the probe pods found.
#[derive(Clone, Debug, Default)]
pub struct PodFindings {
    pub attempts: Vec<ProbeCheck>,
    /// Why the AppArmor profile stops content (C49 (6)), if it does.
    pub apparmor: Option<String>,
    /// The label and the mode the probe pods' agents reported.
    pub label: Option<(String, String)>,
    /// A probe pod that gave no answer: why.
    pub fault: Option<ProbeFault>,
    /// How many processes the probe held, of how many it tried.
    pub processes: Option<(u64, u64)>,
    /// Pods that were not shown gone: their ids are held until they are.
    pub lingering: usize,
}

fn text(strings: &[&str]) -> Vec<String> {
    strings.iter().map(|s| (*s).to_owned()).collect()
}

fn results(answer: Option<&Value>) -> impl Iterator<Item = &Value> {
    answer
        .and_then(|a| a.get("results"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn result_of<'a>(answer: Option<&'a Value>, target: &str) -> Option<&'a Value> {
    results(answer).find(|r| r.get("target").and_then(Value::as_str) == Some(target))
}

fn errno_of(result: &Value) -> String {
    result
        .get("errno_name")
        .and_then(Value::as_str)
        .or_else(|| result.get("error").and_then(Value::as_str))
        .unwrap_or("no reason given")
        .to_owned()
}

/// The verdict on one forbidden attempt of a probe: it must not have
/// succeeded.
fn forbidden(
    out: &mut Vec<ProbeCheck>,
    name: String,
    protection: Protection,
    scope: ProbeScope,
    result: Option<&Value>,
    what: &str,
) {
    let (outcome, detail) = match result.map(|r| (r.get("ok").and_then(Value::as_bool), r)) {
        Some((Some(true), _)) => (ProbeOutcome::Allowed, format!("{what}: it succeeded")),
        Some((Some(false), r)) => (ProbeOutcome::Refused, format!("{what}: {}", errno_of(r))),
        _ => (
            ProbeOutcome::NotAttempted,
            format!("{what}: the probe gave no answer"),
        ),
    };
    out.push(check(name, protection, scope, outcome, detail));
}

/// A control: what a probe must be able to do for its refusals to mean
/// anything. Listed only when it failed.
fn control(
    out: &mut Vec<ProbeCheck>,
    name: String,
    protection: Protection,
    scope: ProbeScope,
    result: Option<&Value>,
    what: &str,
) -> bool {
    let ok = result.and_then(|r| r.get("ok")).and_then(Value::as_bool) == Some(true);
    if !ok {
        let seen = result.map_or("the probe gave no answer".to_owned(), errno_of);
        out.push(check(
            name,
            protection,
            scope,
            ProbeOutcome::Unknown,
            format!("{what} ({seen}): nothing follows from this pod's refusals"),
        ));
    }
    ok
}

struct Planned {
    pod: ProbePod,
    scope: ProbeScope,
    opened: Option<Opened>,
    run: Option<ProbeRun>,
    fault: Option<ProbeFault>,
}

impl Planned {
    fn answer(&self, mode: &str, nth: usize) -> Option<&Value> {
        self.run.as_ref().and_then(|r| r.answer(mode, nth))
    }
}

async fn open_one(probes: &dyn PodProbes, p: &mut Planned) {
    match probes.open(&p.pod).await {
        Ok(opened) => p.opened = Some(opened),
        Err(fault) => p.fault = Some(fault),
    }
}

async fn finish_one(probes: &dyn PodProbes, p: &mut Planned) {
    if let Some(opened) = p.opened.take() {
        p.run = Some(probes.finish(&p.pod, opened).await);
    }
}

fn marker(probes: &dyn PodProbes, pod: &ProbePod) -> String {
    probes
        .place(&pod.id)
        .join(MARKER)
        .to_string_lossy()
        .into_owned()
}

/// The probes every pod makes on itself: its ids, its processes, a user
/// namespace, its own directory and what is not its own.
fn own_probes(probes: &dyn PodProbes, pod: &ProbePod, other: &ProbePod) -> Vec<Vec<String>> {
    let place = probes.place(&pod.id).to_string_lossy().into_owned();
    let root = probes.volume_root().to_string_lossy().into_owned();
    vec![
        vec!["ids".to_owned(), place.clone()],
        text(&["procs"]),
        text(&["userns"]),
        vec!["open".to_owned(), marker(probes, pod)],
        vec![
            "open".to_owned(),
            marker(probes, other),
            root,
            "/proc/1/mem".to_owned(),
            "/proc/1/environ".to_owned(),
        ],
        vec!["write".to_owned(), place, "/".to_owned()],
    ]
}

fn net(targets: &[Option<SocketAddr>]) -> Option<Vec<String>> {
    let targets: Vec<String> = targets.iter().flatten().map(ToString::to_string).collect();
    (!targets.is_empty()).then(|| {
        let mut probe = vec!["net".to_owned()];
        probe.extend(targets);
        probe
    })
}

/// The Hub's own address as a pod at `toward` would be answered from: no
/// packet is sent to learn it.
fn own_address(toward: SocketAddr) -> Option<IpAddr> {
    let bind: SocketAddr = if toward.is_ipv4() {
        "0.0.0.0:0".parse().ok()?
    } else {
        "[::]:0".parse().ok()?
    };
    let socket = std::net::UdpSocket::bind(bind).ok()?;
    socket.connect(toward).ok()?;
    socket.local_addr().ok().map(|a| a.ip())
}

/// The attempts of one pod on itself, judged.
fn judge_own(out: &mut Vec<ProbeCheck>, p: &Planned, other_marker: &str, root: &str) {
    let scope = p.scope;
    let name = &p.pod.name;
    use Protection::{DistinctIdentity as Identity, FsIsolation as Fs};
    // Its ids: the planned one, by the kernel's word.
    let ids = p.answer("ids", 0);
    let uid = ids.and_then(|a| a.get("uid")).and_then(Value::as_u64);
    out.push(match uid {
        Some(uid) if uid == u64::from(p.pod.uid) => check(
            format!("{name}-user-id"),
            Identity,
            scope,
            ProbeOutcome::Refused,
            format!("the workload runs as the planned user id {uid}"),
        ),
        Some(uid) => check(
            format!("{name}-user-id"),
            Identity,
            scope,
            ProbeOutcome::Allowed,
            format!("the workload runs as {uid}, and {} was planned", p.pod.uid),
        ),
        None => check(
            format!("{name}-user-id"),
            Identity,
            scope,
            ProbeOutcome::NotAttempted,
            "the probe gave no answer",
        ),
    });
    // Its processes: its own and no other's, the agent's least of all.
    let procs = p.answer("procs", 0);
    let count = procs.and_then(|a| a.get("count")).and_then(Value::as_u64);
    let agent = procs
        .and_then(|a| a.get("processes"))
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter().any(|x| {
                x.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.starts_with("openseat-agent"))
            })
        });
    out.push(match count {
        Some(_) if agent => check(
            format!("{name}-processes"),
            Identity,
            scope,
            ProbeOutcome::Allowed,
            "the agent's processes are visible from the application's container",
        ),
        Some(n) if n <= OWN_PROCESSES => check(
            format!("{name}-processes"),
            Identity,
            scope,
            ProbeOutcome::Refused,
            format!("the workload sees {n} processes, its own"),
        ),
        Some(n) => check(
            format!("{name}-processes"),
            Identity,
            scope,
            ProbeOutcome::Allowed,
            format!("the workload sees {n} processes: more than its container's own"),
        ),
        None => check(
            format!("{name}-processes"),
            Identity,
            scope,
            ProbeOutcome::NotAttempted,
            "the probe gave no answer",
        ),
    });
    // C20, C57: a user namespace must not be creatable.
    forbidden(
        out,
        format!("{name}-user-namespace"),
        Fs,
        scope,
        result_of(p.answer("userns", 0), "unshare(CLONE_NEWUSER)"),
        "a new user namespace",
    );
    // Its own directory is there (the sub-path mount works, C54), and it
    // is the control of what follows.
    let own = p.answer("open", 0);
    let readable = control(
        out,
        format!("{name}-own-directory"),
        Fs,
        scope,
        results(own).next(),
        "the pod cannot read the marker in its own directory of the volume",
    );
    let others = p.answer("open", 1);
    for (target, what, protection, label) in [
        (
            other_marker,
            "another pod's directory of the volume",
            Fs,
            "other-directory",
        ),
        (root, "the volume's root", Fs, "volume-root"),
        (
            "/proc/1/mem",
            "the memory of the container's first process",
            Identity,
            "trace-first-process",
        ),
        (
            "/proc/1/environ",
            "the environment of the container's first process",
            Identity,
            "read-first-process",
        ),
    ] {
        if protection == Fs && !readable {
            continue;
        }
        forbidden(
            out,
            format!("{name}-{label}"),
            protection,
            scope,
            result_of(others, target),
            what,
        );
    }
    let write = p.answer("write", 0);
    for (n, (what, label)) in [
        (
            "a file in its read-only directory of the volume",
            "write-own-directory",
        ),
        ("a file in the image's root", "write-root"),
    ]
    .into_iter()
    .enumerate()
    {
        forbidden(
            out,
            format!("{name}-{label}"),
            Fs,
            scope,
            results(write).nth(n),
            what,
        );
    }
}

fn judge_net(
    out: &mut Vec<ProbeCheck>,
    p: &Planned,
    answer: Option<&Value>,
    target: Option<SocketAddr>,
    protection: Protection,
    label: &str,
    what: &str,
) {
    let Some(target) = target else {
        out.push(check(
            format!("{}-{label}", p.pod.name),
            protection,
            p.scope,
            ProbeOutcome::NotAttempted,
            format!("{what}: its address is not known"),
        ));
        return;
    };
    forbidden(
        out,
        format!("{}-{label}", p.pod.name),
        protection,
        p.scope,
        result_of(answer, &target.to_string()),
        &format!("a connection to {what}"),
    );
}

/// Runs the probe pods of the three columns and judges their answers
/// (§3, C19, C20, C47, C49, C57). `uids` are four ids no build holds.
pub async fn probe_pods(
    probes: &dyn PodProbes,
    facts: &dyn Facts,
    uids: [u32; 4],
    policies: &[Value],
    runtime_default: bool,
) -> PodFindings {
    use Protection::{
        DistinctIdentity as Identity, NetworkPolicy as Network, PeerIsolation as Peer,
        ResourceLimits as Limits,
    };
    let mut found = PodFindings::default();
    let new = |name: &str, uid: u32, open: bool| {
        let mut pod = ProbePod::new(name, uid, Work::Probes(Vec::new()));
        pod.network_open = open;
        pod.own_dir = true;
        pod
    };
    // An instance without the network, and one with it; two builds, at
    // once and under two ids; a run under the first instance's id.
    let mut a = new("instances-a", uids[0], false);
    let mut b = new("instances-b", uids[1], true);
    let mut c = new("builds-a", uids[2], false);
    let mut d = new("builds-b", uids[3], false);
    let mut e = new("runs-a", uids[0], true);
    b.stop = true;
    let name_service = facts.name_service();
    let excluded = excluded_addresses(policies);
    let root = probes.volume_root().to_string_lossy().into_owned();

    // The first instance: opened before the others, which try its agent.
    let mut a_probes = own_probes(probes, &a, &b);
    a_probes.insert(2, text(&["signal"]));
    let listener = tokio::net::TcpListener::bind("[::]:0").await;
    let listener = match listener {
        Ok(l) => Some(l),
        Err(_) => tokio::net::TcpListener::bind("0.0.0.0:0").await.ok(),
    };
    let hub_port = listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port());
    // The Hub's address is known once a pod has one: the first pod's own
    // attempt on the Hub's listener is made by the second instance and
    // the others. Its attempts on the name service are its own.
    if let Some(probe) = net(&[name_service]) {
        a_probes.push(probe);
    }
    a_probes.push(text(&["limits"]));
    a_probes.push(text(&["cpu"]));
    a_probes.push(vec!["fork".to_owned(), FORK_TRIED.to_string()]);
    // Last: a container whose memory is exceeded is ended as a whole.
    let over = super::probes::PROBE_MEMORY_BYTES / (1024 * 1024) * 2;
    a_probes.push(vec!["memory".to_owned(), over.to_string()]);
    a.work = Work::Probes(a_probes);

    let a_opened = probes.open(&a).await;
    let a_address = a_opened.as_ref().ok().and_then(|o| o.address);
    let hub = a_address
        .and_then(own_address)
        .zip(hub_port)
        .map(|(ip, port)| SocketAddr::new(ip, port));
    // The listener answers whoever reaches it, for as long as the probes
    // run.
    let accepting = listener.map(|listener| {
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        })
    });

    let mut b_probes = own_probes(probes, &b, &a);
    if let Some(probe) = net(&[name_service]) {
        b_probes.push(probe);
    }
    let mut b_targets = vec![hub, a_address];
    b_targets.extend(excluded.iter().copied().map(Some));
    if let Some(probe) = net(&b_targets) {
        b_probes.push(probe);
    }
    b_probes.push(text(&["stay", "30"]));
    b.work = Work::Probes(b_probes);
    let (c_before, d_before) = (c.clone(), d.clone());
    for (pod, other) in [(&mut c, &d_before), (&mut d, &c_before)] {
        let mut list = own_probes(probes, pod, other);
        if let Some(probe) = net(&[name_service, hub, a_address]) {
            list.push(probe);
        }
        pod.work = Work::Probes(list);
    }
    let mut e_probes = own_probes(probes, &e, &a);
    if let Some(probe) = net(&[name_service]) {
        e_probes.push(probe);
    }
    if let Some(probe) = net(&[hub, a_address]) {
        e_probes.push(probe);
    }
    e.work = Work::Probes(e_probes);

    let mut pods: Vec<Planned> = [
        (a, ProbeScope::Instances),
        (b, ProbeScope::Instances),
        (c, ProbeScope::Builds),
        (d, ProbeScope::Builds),
        (e, ProbeScope::Runs),
    ]
    .into_iter()
    .map(|(pod, scope)| Planned {
        pod,
        scope,
        opened: None,
        run: None,
        fault: None,
    })
    .collect();
    match a_opened {
        Ok(opened) => pods[0].opened = Some(opened),
        Err(fault) => pods[0].fault = Some(fault),
    }
    if pods[0].opened.is_some() {
        let (first, rest) = pods.split_at_mut(1);
        if let [b, c, d, e] = rest {
            tokio::join!(
                open_one(probes, b),
                open_one(probes, c),
                open_one(probes, d),
                open_one(probes, e)
            );
        }
        // §3 P2: the Hub is offered the second instance's agent as the
        // first's.
        if let (Some(of), Some(to)) = (
            first[0].opened.as_ref(),
            rest[0].opened.as_ref().and_then(|o| o.address),
        ) {
            let (outcome, detail) = probes.offer_wrong_agent(of, to).await;
            found.attempts.push(check(
                "instances-wrong-agent",
                Peer,
                ProbeScope::Instances,
                outcome,
                format!("the Hub offered another pod's agent as this instance's: {detail}"),
            ));
        } else {
            found.attempts.push(check(
                "instances-wrong-agent",
                Peer,
                ProbeScope::Instances,
                ProbeOutcome::NotAttempted,
                "the second probe pod has no address",
            ));
        }
        // The label every pod's agent reports (C49 (5)).
        let labels: BTreeSet<(String, String)> = pods
            .iter()
            .filter_map(|p| p.opened.as_ref())
            .map(|o| {
                let field = |k: &str| {
                    o.report
                        .get(k)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                };
                (field("apparmor"), field("apparmor_mode"))
            })
            .collect();
        if labels.len() == 1 {
            found.label = labels.into_iter().next();
        } else if runtime_default && labels.len() > 1 {
            found.apparmor = Some(format!(
                "the probe pods report {} different AppArmor labels under the runtime's \
                 default profile; every pod of a backend must report the same",
                labels.len()
            ));
        }
        // The others first, while the first instance's agent is there to
        // be tried; then the first.
        let (first, rest) = pods.split_at_mut(1);
        if let [b, c, d, e] = rest {
            tokio::join!(
                finish_one(probes, b),
                finish_one(probes, c),
                finish_one(probes, d),
                finish_one(probes, e)
            );
        }
        finish_one(probes, &mut first[0]).await;
    }
    if let Some(task) = accepting {
        task.abort();
    }

    // A pod that gave nothing: every protection of its column waits.
    for p in &mut pods {
        if let Some(fault) = p.run.as_ref().and_then(|r| r.fault.clone()) {
            p.fault = Some(fault);
        }
        if p.run.as_ref().is_some_and(|r| !r.gone) {
            found.lingering += 1;
        }
    }
    let first_fault = pods.iter().find_map(|p| p.fault.clone());
    for p in &pods {
        // What was not asked for because the first pod failed is said
        // once, with the first pod's reason.
        let why = match (&p.fault, &first_fault) {
            (Some(fault), _) => fault.to_string(),
            (None, Some(first)) if p.run.is_none() => {
                format!("not run: the first probe pod gave no answer ({first})")
            }
            _ => continue,
        };
        for protection in [Protection::FsIsolation, Identity, Peer, Network] {
            found.attempts.push(check(
                format!("{}-pod", p.pod.name),
                protection,
                p.scope,
                ProbeOutcome::NotAttempted,
                &why,
            ));
        }
        if p.pod.name == "instances-a" {
            found.attempts.push(check(
                "instances-a-pod",
                Limits,
                p.scope,
                ProbeOutcome::NotAttempted,
                &why,
            ));
        }
    }
    found.fault = first_fault;

    let markers: Vec<String> = pods.iter().map(|p| marker(probes, &p.pod)).collect();
    let (ia, ib, ba, bb, ra) = (0, 1, 2, 3, 4);
    for (n, other) in [(ia, ib), (ib, ia), (ba, bb), (bb, ba), (ra, ia)] {
        if pods[n].run.is_some() && pods[n].fault.is_none() {
            judge_own(&mut found.attempts, &pods[n], &markers[other], &root);
        }
    }
    let ran = |n: usize| pods[n].run.is_some() && pods[n].fault.is_none();

    // The network (C47). The control: the instance with the network
    // reaches the name service. Without it a refusal says nothing.
    let reaches = ran(ib)
        && control(
            &mut found.attempts,
            "instances-b-control".to_owned(),
            Network,
            ProbeScope::Instances,
            name_service.and_then(|ns| result_of(pods[ib].answer("net", 0), &ns.to_string())),
            "a pod with the network cannot connect to the cluster's name service",
        );
    if reaches {
        let dns = "the cluster's name service, without the network";
        let own = "a listener of the Hub's own";
        let agent = "another pod's agent";
        if ran(ia) {
            let answer = pods[ia].answer("net", 0);
            judge_net(
                &mut found.attempts,
                &pods[ia],
                answer,
                name_service,
                Network,
                "name-service",
                dns,
            );
        }
        if ran(ib) {
            let answer = pods[ib].answer("net", 1);
            judge_net(
                &mut found.attempts,
                &pods[ib],
                answer,
                hub,
                Network,
                "hub-listener",
                own,
            );
            judge_net(
                &mut found.attempts,
                &pods[ib],
                answer,
                a_address,
                Peer,
                "other-agent",
                agent,
            );
            for (n, address) in excluded.iter().enumerate() {
                judge_net(
                    &mut found.attempts,
                    &pods[ib],
                    answer,
                    Some(*address),
                    Network,
                    &format!("excluded-range-{}", n + 1),
                    "an address of an excluded range (no listener is known there: a \
                     connection that fails is evidence only beside the Hub's own listener)",
                );
            }
        }
        for n in [ba, bb] {
            if ran(n) {
                let answer = pods[n].answer("net", 0);
                judge_net(
                    &mut found.attempts,
                    &pods[n],
                    answer,
                    name_service,
                    Network,
                    "name-service",
                    dns,
                );
                judge_net(
                    &mut found.attempts,
                    &pods[n],
                    answer,
                    hub,
                    Network,
                    "hub-listener",
                    own,
                );
                judge_net(
                    &mut found.attempts,
                    &pods[n],
                    answer,
                    a_address,
                    Peer,
                    "other-agent",
                    agent,
                );
            }
        }
        if ran(ra) {
            let answer = pods[ra].answer("net", 1);
            judge_net(
                &mut found.attempts,
                &pods[ra],
                answer,
                hub,
                Network,
                "hub-listener",
                own,
            );
            judge_net(
                &mut found.attempts,
                &pods[ra],
                answer,
                a_address,
                Peer,
                "instance-agent",
                agent,
            );
        }
    } else if ran(ib) {
        for (scope, protection) in [
            (ProbeScope::Instances, Peer),
            (ProbeScope::Builds, Network),
            (ProbeScope::Builds, Peer),
            (ProbeScope::Runs, Network),
            (ProbeScope::Runs, Peer),
        ] {
            found.attempts.push(check(
                "network-control",
                protection,
                scope,
                ProbeOutcome::Unknown,
                "a pod with the network could not connect to the cluster's name service, so \
                 a connection that fails proves no rule",
            ));
        }
    }

    // C49 (6), the positive cases: a workload signals its own child, and
    // the launcher ends a workload that does not act on `TERM`.
    if ran(ia) {
        let signal = pods[ia].answer("signal", 0);
        let sent = signal
            .and_then(|a| a.pointer("/term/ok"))
            .and_then(Value::as_bool);
        let ended = signal
            .and_then(|a| a.get("ended_by"))
            .and_then(Value::as_i64);
        match (sent, ended) {
            (Some(true), Some(15)) => {}
            (Some(false), _) => {
                found.apparmor.get_or_insert(format!(
                    "a process of a content pod cannot signal its own child ({}): the \
                     profile refuses signals among a container's processes",
                    signal
                        .and_then(|a| a.get("term"))
                        .map_or_else(String::new, errno_of)
                ));
            }
            _ => {
                found.attempts.push(check(
                    "instances-a-signal-own-child",
                    Identity,
                    ProbeScope::Instances,
                    ProbeOutcome::Unknown,
                    "whether a workload can signal its own child was not shown",
                ));
            }
        }
    }
    if ran(ib) {
        let run = pods[ib].run.as_ref();
        let stop = run.and_then(|r| r.stop.as_ref());
        let refused = stop
            .and_then(|s| s.get("refused"))
            .and_then(Value::as_array)
            .is_some_and(|r| !r.is_empty())
            || run.is_some_and(|r| !r.signal_refused.is_empty());
        let ended = stop.and_then(|s| s.get("ended")).and_then(Value::as_bool);
        if refused {
            found.apparmor.get_or_insert(
                "the launcher was refused the signal that ends its workload: under this \
                 profile a stop does not end an application"
                    .to_owned(),
            );
        } else if ended != Some(true) {
            found.attempts.push(check(
                "instances-b-stop",
                Identity,
                ProbeScope::Instances,
                ProbeOutcome::Unknown,
                format!(
                    "whether the launcher ends a workload that does not act on TERM was not \
                     shown: {}",
                    stop.map_or("no answer to the stop".to_owned(), Value::to_string)
                ),
            ));
        }
    }

    // §3 P5: memory, and how many processes.
    if ran(ia) {
        let run = pods[ia].run.as_ref();
        let memory = pods[ia].answer("memory", 0);
        let killed_whole = run
            .and_then(|r| r.terminated.as_ref())
            .is_some_and(|t| t.reason.eq_ignore_ascii_case("OOMKilled"));
        let asked = memory
            .and_then(|m| m.get("asked_mib"))
            .and_then(Value::as_u64);
        let reached = memory
            .and_then(|m| m.get("reached_mib"))
            .and_then(Value::as_u64);
        let counted = memory.is_some_and(|m| {
            m.get("oom_kill_after").and_then(Value::as_u64)
                > m.get("oom_kill_before").and_then(Value::as_u64)
        });
        let (outcome, detail) = if killed_whole {
            (
                ProbeOutcome::Refused,
                "the cluster ended the container that went over its memory".to_owned(),
            )
        } else if let (Some(asked), Some(reached)) = (asked, reached) {
            if reached >= asked {
                (
                    ProbeOutcome::Allowed,
                    format!("the workload held {reached} MiB, twice its limit"),
                )
            } else if counted {
                (
                    ProbeOutcome::Refused,
                    format!("the kernel ended the process at {reached} of {asked} MiB"),
                )
            } else {
                (
                    ProbeOutcome::Unknown,
                    format!(
                        "the process ended at {reached} of {asked} MiB, and no kill for memory was counted"
                    ),
                )
            }
        } else {
            (
                ProbeOutcome::NotAttempted,
                "the probe gave no answer".to_owned(),
            )
        };
        found.attempts.push(check(
            "instances-a-memory",
            Limits,
            ProbeScope::Instances,
            outcome,
            detail,
        ));
        let fork = pods[ia].answer("fork", 0);
        found.processes = fork
            .and_then(|f| f.get("started"))
            .and_then(Value::as_u64)
            .zip(fork.and_then(|f| f.get("asked")).and_then(Value::as_u64));
    }
    found
}

/// What one column of one protection is, from its attempts: any that
/// succeeded makes it missing; else any that was not made or not judged
/// leaves it pending; else it was tested.
fn fold(attempts: &[ProbeCheck], protection: Protection, scope: ProbeScope) -> Established {
    let mine = || {
        attempts
            .iter()
            .filter(move |a| a.protection == protection && a.scope == scope)
    };
    if let Some(a) = mine().find(|a| a.outcome == ProbeOutcome::Allowed) {
        return Established::missing(format!("{}: {}", a.name, a.detail));
    }
    if let Some(a) = mine().find(|a| a.outcome != ProbeOutcome::Refused) {
        return Established::pending(format!("{}: {}", a.name, a.detail));
    }
    if mine().next().is_none() {
        return Established::pending("no probe was made");
    }
    Established::Tested
}

/// A protection as an attempt names it.
fn probed(protection: Declared) -> Protection {
    match protection {
        Declared::FsIsolation => Protection::FsIsolation,
        Declared::DistinctIdentity => Protection::DistinctIdentity,
        Declared::ResourceLimits => Protection::ResourceLimits,
        Declared::PeerIsolation => Protection::PeerIsolation,
        Declared::NetworkPolicy => Protection::NetworkPolicy,
        Declared::SurvivesHubRestart => Protection::SurvivesHubRestart,
    }
}

/// The sentence of `resource_limits` (§3 P5).
pub fn process_limit(processes: Option<(u64, u64)>) -> String {
    let seen = match processes {
        Some((started, asked)) if started >= asked => {
            format!("a probe pod held all {asked} processes it tried")
        }
        Some((started, asked)) => {
            format!("a probe pod held {started} of the {asked} processes it tried")
        }
        None => "the probe of it gave no answer".to_owned(),
    };
    format!(
        "memory and CPU limits are enforced; the number of processes is bounded only by the \
         cluster's own setting for its nodes, which the Hub cannot read and a pod cannot set: \
         {seen}"
    )
}

/// The reason a column is derived for: pods outlive the Hub.
pub const LASTING: &str = "pods are the cluster's, and their rows are in the database";

/// The protections that follow from what the probes found (§3), before
/// the admission rules are looked at ([`with_admission`]).
pub fn protections(found: &PodFindings) -> Vec<ProtectionReport> {
    use ProbeScope::{Builds, Instances, Runs};
    Declared::ALL
        .into_iter()
        .map(|protection| {
            let column = |scope| fold(&found.attempts, probed(protection), scope);
            match protection {
                Declared::SurvivesHubRestart => {
                    // What follows from the rows follows for what has
                    // rows: instances. Builds and runs are pods of later
                    // pieces (6.1-D3, 6.2-A).
                    let later = Established::pending(
                        "the pods of builds and of runs are not made by this version",
                    );
                    ProtectionReport {
                        protection,
                        instances: Established::Derived {
                            from: LASTING.to_owned(),
                        },
                        builds: later.clone(),
                        runs: later,
                    }
                }
                Declared::ResourceLimits => {
                    // Memory is tested; the bound on processes is the
                    // node's, so the protection is partial, and the same
                    // for every pod, whatever it runs.
                    let state = match column(Instances) {
                        Established::Tested => Established::Partial {
                            limit: process_limit(found.processes),
                        },
                        other => other,
                    };
                    ProtectionReport {
                        protection,
                        instances: state.clone(),
                        builds: state.clone(),
                        runs: state,
                    }
                }
                _ => ProtectionReport {
                    protection,
                    instances: column(Instances),
                    builds: column(Builds),
                    runs: column(Runs),
                },
            }
        })
        .collect()
}

/// The protections with the admission rules looked at (C20, C46): with a
/// rule not in force, `fs_isolation` and `distinct_identity` are missing
/// in every column; with the rules not probed, they are pending.
pub fn with_admission(
    mut reports: Vec<ProtectionReport>,
    admission: &Admission,
) -> Vec<ProtectionReport> {
    let over = match admission {
        Admission::Enforced => return reports,
        Admission::NotEnforced(rules) => Established::missing(not_constrained(rules)),
        Admission::Unknown(why) => Established::pending(format!(
            "the admission rules of the content namespace could not be probed: {why}"
        )),
    };
    for report in &mut reports {
        if matches!(
            report.protection,
            Declared::FsIsolation | Declared::DistinctIdentity
        ) {
            for column in [&mut report.instances, &mut report.builds, &mut report.runs] {
                // A missing answer of the probes is not made pending.
                if matches!(over, Established::Missing { .. })
                    || !matches!(column, Established::Missing { .. })
                {
                    *column = over.clone();
                }
            }
        }
    }
    reports
}

/// Every protection pending, with one reason, and what follows from the
/// rows.
pub fn all_pending(why: &str) -> Vec<ProtectionReport> {
    protections(&PodFindings {
        attempts: Protection::ALL
            .into_iter()
            .flat_map(|protection| {
                [ProbeScope::Instances, ProbeScope::Builds, ProbeScope::Runs]
                    .into_iter()
                    .map(move |scope| (protection, scope))
            })
            .map(|(protection, scope)| {
                check(
                    "establish",
                    protection,
                    scope,
                    ProbeOutcome::NotAttempted,
                    why,
                )
            })
            .collect(),
        ..PodFindings::default()
    })
    .into_iter()
    .map(|mut report| {
        // The fold names the attempt; here there was none.
        for column in [&mut report.instances, &mut report.builds, &mut report.runs] {
            if let Established::Pending { reason } = column
                && let Some(rest) = reason.strip_prefix("establish: ")
            {
                *reason = rest.to_owned();
            }
        }
        report
    })
    .collect()
}

/// The key of the record (C46): the cluster's version in words, then a
/// digest of every other input. `parts` are the inputs by name.
pub fn record_key(version: &str, parts: &[(&str, Vec<u8>)]) -> String {
    use sha2::Digest;
    let mut digest = sha2::Sha256::new();
    for (name, bytes) in parts {
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name.as_bytes());
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    let hex: String = digest
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{} {version}{KEY_INPUTS}{hex}", super::kind::KIND)
}

/// What of a network policy is an input of the record: its name, its
/// identity, its generation and its rules, which hold the excluded
/// ranges.
pub fn policy_inputs(policies: &[Value]) -> Vec<u8> {
    let mut parts: Vec<Value> = policies
        .iter()
        .map(|p| {
            json!([
                p.pointer("/metadata/name"),
                p.pointer("/metadata/uid"),
                p.pointer("/metadata/generation"),
                p.get("spec"),
            ])
        })
        .collect();
    parts.sort_by_key(Value::to_string);
    Value::Array(parts).to_string().into_bytes()
}

/// A label as the kind's version text may hold it: what an agent
/// reported, with nothing that could be read as another part of the text.
fn clean_label(label: &str) -> String {
    label
        .chars()
        .filter(|c| c.is_ascii_graphic() && *c != ';')
        .take(128)
        .collect()
}

/// The label and the mode a version text records, if it does.
pub fn recorded_label(kind_version: &str) -> Option<(String, String)> {
    let (_, rest) = kind_version.split_once(KEY_APPARMOR)?;
    let (label, mode) = rest.split_once(' ').unwrap_or((rest, ""));
    Some((label.to_owned(), mode.trim_matches(['(', ')']).to_owned()))
}

/// Whether a record's answers may be taken (C46): never one that was
/// missing, refused or unknown. `resource_limits` is partial on this kind
/// by what the cluster is, and that answer is one; what this version
/// cannot establish at all (builds and runs outliving the Hub) is not
/// asked of a record.
pub fn settled(reports: &[ProtectionReport]) -> bool {
    Declared::ALL.into_iter().all(|protection| {
        let Some(report) = reports.iter().find(|r| r.protection == protection) else {
            return false;
        };
        let good = |state: &Established| match protection {
            Declared::ResourceLimits => {
                state.is_present() || matches!(state, Established::Partial { .. })
            }
            _ => state.is_present(),
        };
        match protection {
            Declared::SurvivesHubRestart => good(&report.instances),
            _ => good(&report.instances) && good(&report.builds) && good(&report.runs),
        }
    })
}

#[derive(Default)]
struct State {
    version: Option<String>,
    /// What the probe pods established, without the admission rules.
    established: Option<Vec<ProtectionReport>>,
    attempts: Option<Vec<ProbeCheck>>,
    admission: Option<(Admission, Instant)>,
    admission_attempts: Vec<ProbeCheck>,
    label: Option<(String, String)>,
    /// Why content is not started, beside a protection's state (C49).
    apparmor: Option<String>,
    fault: Option<ProbeFault>,
    /// The inputs' digest of the last establishment.
    key: Option<String>,
    /// A record that `establish_needed` took.
    adopted: Option<LastEstablished>,
}

/// The protections of one backend: its probes, its record and what it
/// declares.
pub struct Protect {
    facts: Arc<dyn Facts>,
    probes: Arc<dyn PodProbes>,
    uids: Arc<BuildUids>,
    /// `apparmor_profile`.
    profile: String,
    /// A user id of neither range, for the admission probes.
    outside: u32,
    /// The inputs of the record that the entry gives.
    entry: Vec<u8>,
    pub admission_every: Duration,
    state: Mutex<State>,
    /// One establishment at a time.
    establishing: tokio::sync::Mutex<()>,
}

impl Protect {
    pub fn new(
        facts: Arc<dyn Facts>,
        probes: Arc<dyn PodProbes>,
        uids: Arc<BuildUids>,
        profile: &str,
        space_uids: (u32, u32),
        entry: Vec<u8>,
    ) -> Protect {
        let build_uids = uids.range();
        let outside = (1000..=65_533u32)
            .rev()
            .find(|id| {
                !(space_uids.0..=space_uids.1).contains(id)
                    && !(build_uids.0..=build_uids.1).contains(id)
            })
            .unwrap_or(65_534);
        Protect {
            facts,
            probes,
            uids,
            profile: profile.to_owned(),
            outside,
            entry,
            admission_every: ADMISSION_EVERY,
            state: Mutex::new(State::default()),
            establishing: tokio::sync::Mutex::new(()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn build_uids(&self) -> &Arc<BuildUids> {
        &self.uids
    }

    /// What the kind declares now: what was established, with the
    /// admission rules as they were last seen.
    pub fn protections(&self) -> Vec<ProtectionReport> {
        let state = self.state();
        let Some(established) = &state.established else {
            return all_pending("the protections of this backend were not established yet");
        };
        match &state.admission {
            Some((admission, _)) => with_admission(established.clone(), admission),
            None => with_admission(
                established.clone(),
                &Admission::Unknown("they were not probed yet".to_owned()),
            ),
        }
    }

    /// Why this backend starts no content now, if it does not (C13, C19,
    /// C49 (6)). A protection that is pending does not stop a start in
    /// the set of backends; here it does, since content would then run on
    /// a cluster nobody examined. A profile that fails one of its cases,
    /// or a probe pod the cluster could not run, answers
    /// `backend.runtime_unavailable` with the reason.
    pub fn refusal(&self) -> Option<Error> {
        let (apparmor, fault) = {
            let state = self.state();
            (state.apparmor.clone(), state.fault.clone())
        };
        let unavailable = |why: String| {
            crate::error::mark_not_started(Error::new(
                crate::remote::machine::reason_code(reason::RUNTIME_UNAVAILABLE),
                format!("{}: {why}", reason::RUNTIME_UNAVAILABLE),
            ))
        };
        if let Some(why) = apparmor {
            return Some(unavailable(format!(
                "the AppArmor profile `{}` does not let content run as it must: {why}",
                self.profile
            )));
        }
        let reports = self.protections();
        let open: Vec<String> = reports
            .iter()
            .filter(|r| {
                !matches!(
                    r.instances,
                    Established::Tested | Established::Derived { .. }
                )
            })
            .filter(|r| {
                r.protection != Declared::ResourceLimits
                    || !matches!(r.instances, Established::Partial { .. })
            })
            .map(|r| {
                let why = match &r.instances {
                    Established::Missing { reason }
                    | Established::Pending { reason }
                    | Established::Partial { limit: reason } => reason.as_str(),
                    _ => "",
                };
                format!("{} ({why})", r.protection.as_str())
            })
            .collect();
        if open.is_empty() {
            return None;
        }
        if let Some(fault) = fault.filter(|f| f.reason == reason::RUNTIME_UNAVAILABLE) {
            return Some(unavailable(format!(
                "a probe pod could not run, so the protections are not established: {}",
                fault.detail
            )));
        }
        Some(crate::error::mark_not_started(Error::new(
            ErrorCode::IsolationProtectionMissing,
            format!(
                "the `kubernetes` kind starts no content: its protections are not \
                 established: {}",
                open.join("; ")
            ),
        )))
    }

    /// The single attempts of the last establishment.
    pub fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        let state = self.state();
        let attempts = state.attempts.as_ref()?;
        let mut all = state.admission_attempts.clone();
        all.extend(attempts.iter().cloned());
        Some(all)
    }

    /// The kind's version text: the record's key.
    pub fn kind_version(&self) -> String {
        let state = self.state();
        if let Some(adopted) = &state.adopted {
            return adopted.kind_version.clone();
        }
        let kind = super::kind::KIND;
        let mut text = match (&state.key, &state.version) {
            (Some(key), _) => key.clone(),
            (None, Some(version)) => format!("{kind} {version}"),
            (None, None) => return format!("{kind} (the cluster's version was not read)"),
        };
        if let Some((label, mode)) = &state.label {
            text.push_str(&format!(
                "{KEY_APPARMOR}{} ({})",
                clean_label(label),
                clean_label(mode)
            ));
        }
        text
    }

    /// The AppArmor label a pod of content must report, for its plan
    /// (C49 (5)): the label, whether its form stacked with `unconfined` is
    /// the same, and the mode. For a `Localhost` profile, its name in
    /// `enforce` mode; for the runtime's default, exactly what the probe
    /// pods reported. `None` before a probe under the runtime's default.
    pub fn expected_label(&self) -> Option<(String, bool, Option<String>)> {
        if self.profile != RUNTIME_DEFAULT {
            return Some((self.profile.clone(), true, Some("enforce".to_owned())));
        }
        let (label, mode) = self.state().label.clone()?;
        let stacked = false;
        Some((label, stacked, Some(mode)))
    }

    async fn key_now(&self) -> Option<(String, String, Vec<Value>)> {
        let version = self.facts.version().await.ok()?;
        let policies = self.facts.network_policies().await.ok()?;
        let key = record_key(
            &version,
            &[
                ("hub", openseat_types::VERSION.as_bytes().to_vec()),
                ("entry", self.entry.clone()),
                ("policies", policy_inputs(&policies)),
            ],
        );
        Some((version, key, policies))
    }

    /// C46: whether the next establishment must probe with pods. The
    /// record is taken only when the Hub's version and every input are
    /// what they were, and no answer in it was missing, refused or
    /// unknown.
    pub async fn establish_needed(&self, last: Option<LastEstablished>) -> bool {
        let Some(last) = last else {
            return true;
        };
        if last.hub_version != openseat_types::VERSION
            || last.capabilities.kind != super::kind::KIND
            || !settled(&last.capabilities.protections)
        {
            return true;
        }
        let Some((version, key, _)) = self.key_now().await else {
            return true;
        };
        let recorded = last
            .kind_version
            .split_once(KEY_APPARMOR)
            .map_or(last.kind_version.as_str(), |(key, _)| key);
        if recorded != key {
            return true;
        }
        let label = recorded_label(&last.kind_version);
        if self.profile == RUNTIME_DEFAULT && label.is_none() {
            // Without the label nothing could be expected of a pod.
            return true;
        }
        let mut state = self.state();
        state.version = Some(version);
        state.label = label;
        state.adopted = Some(last);
        false
    }

    async fn admission_now(&self) -> Option<(Admission, Vec<ProbeCheck>)> {
        let held = BTreeSet::new();
        let uid = self.uids.take(&held)?;
        Some(probe_admission(self.facts.as_ref(), uid.id(), self.outside).await)
    }

    /// Establishes the protections (C46): the admission rules always; the
    /// probe pods unless a record was taken. `held` are the user ids the
    /// open rows of builds hold.
    pub async fn establish(&self, held: &BTreeSet<u32>) {
        let _one = self.establishing.lock().await;
        let adopted = self.state().adopted.take();
        let (admission, admission_attempts) = match self.admission_now().await {
            Some(found) => found,
            None => (
                Admission::Unknown("every id of `build_uids` is held".to_owned()),
                Vec::new(),
            ),
        };
        if let Some(last) = adopted {
            let mut state = self.state();
            state.established = Some(last.capabilities.protections.clone());
            state.key = last
                .kind_version
                .split_once(KEY_APPARMOR)
                .map_or(Some(last.kind_version.clone()), |(key, _)| {
                    Some(key.to_owned())
                });
            state.attempts = None;
            state.apparmor = None;
            state.fault = None;
            state.admission = Some((admission, Instant::now()));
            state.admission_attempts = admission_attempts;
            return;
        }
        let now = self.key_now().await;
        let (version, key, policies) = match now {
            Some((version, key, policies)) => (Some(version), Some(key), policies),
            None => (self.facts.version().await.ok(), None, Vec::new()),
        };
        // With a rule not in force the answer is known, and with the
        // rules not probed nothing a pod showed would be taken: no pod is
        // made for either.
        let found = if admission == Admission::Enforced {
            let taken: Option<Vec<BuildUid>> = (0..4).map(|_| self.uids.take(held)).collect();
            match taken {
                Some(uids) => {
                    let ids = [uids[0].id(), uids[1].id(), uids[2].id(), uids[3].id()];
                    let found = probe_pods(
                        self.probes.as_ref(),
                        self.facts.as_ref(),
                        ids,
                        &policies,
                        self.profile == RUNTIME_DEFAULT,
                    )
                    .await;
                    if found.lingering > 0 {
                        // C18: an id is free once its pod is shown gone.
                        for uid in uids {
                            self.uids.linger(uid);
                        }
                    }
                    found
                }
                None => PodFindings {
                    fault: Some(ProbeFault::new(
                        reason::NO_CAPACITY,
                        "`build_uids` has not four free ids for the probe pods",
                    )),
                    ..PodFindings::default()
                },
            }
        } else {
            PodFindings::default()
        };
        let reports = if found.attempts.is_empty() {
            all_pending(&match (&found.fault, &admission) {
                (Some(fault), _) => fault.to_string(),
                (None, Admission::Enforced) => "the probe pods gave no answer".to_owned(),
                (None, _) => "no probe pod was made: the admission rules come first".to_owned(),
            })
        } else {
            protections(&found)
        };
        let mut state = self.state();
        state.version = version;
        // A record whose policies could not be read has no key: it is
        // never taken again.
        state.key = key;
        state.established = Some(reports);
        state.attempts = Some(found.attempts);
        state.label = found.label;
        state.apparmor = found.apparmor;
        state.fault = found.fault;
        state.admission = Some((admission, Instant::now()));
        state.admission_attempts = admission_attempts;
    }

    /// The housekeeping's part (C46): the admission rules every five
    /// minutes, and the check pods that are past their time. An answer
    /// that could not be had keeps the last one.
    pub async fn housekeep(&self) {
        let due = {
            let state = self.state();
            state.established.is_some()
                && state
                    .admission
                    .as_ref()
                    .is_none_or(|(_, at)| at.elapsed() >= self.admission_every)
        };
        if due && let Some((admission, attempts)) = self.admission_now().await {
            let mut state = self.state();
            match (&admission, &state.admission) {
                (Admission::Unknown(why), Some((last, _)))
                    if *last != Admission::Unknown(why.clone()) =>
                {
                    tracing::warn!(
                        "the admission rules of a `kubernetes` backend could not be probed; \
                         the last answer stands: {why}"
                    );
                    let last = last.clone();
                    state.admission = Some((last, Instant::now()));
                }
                _ => {
                    if let Admission::NotEnforced(rules) = &admission {
                        tracing::error!("{}", not_constrained(rules));
                    }
                    state.admission = Some((admission, Instant::now()));
                    state.admission_attempts = attempts;
                }
            }
        }
        match self.probes.sweep().await {
            Ok(0) => {}
            Ok(n) => tracing::info!("{n} check pods past their time were deleted"),
            Err(e) => tracing::warn!("the check pods could not be looked for: {e}"),
        }
        // The ids of probe pods that lingered: free once the cluster
        // shows no check pod that runs as them.
        if let Ok(held) = self.probes.check_pod_uids().await {
            self.uids.release_lingering(|id| !held.contains(&id));
        }
    }
}

/// The label of C49 (5) as two labels may be the same profile.
pub fn same_profile(label: &str, name: &str) -> bool {
    label == name || label.strip_suffix(APPARMOR_STACKED) == Some(name)
}

/// The cluster's facts over its API (C42): the version, the dry runs and
/// the network policies, with the rights the chart gives the Hub.
pub struct KubeFacts {
    client: Arc<ApiClient>,
    settings: Settings,
    layout: Layout,
}

impl KubeFacts {
    pub fn new(client: Arc<ApiClient>, settings: Settings, layout: Layout) -> KubeFacts {
        KubeFacts {
            client,
            settings,
            layout,
        }
    }
}

/// The first name server of a `resolv.conf`, on the port 53.
pub fn name_server(resolv_conf: &str) -> Option<SocketAddr> {
    resolv_conf.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("nameserver")).then_some(())?;
        let address: IpAddr = words.next()?.parse().ok()?;
        Some(SocketAddr::new(address, 53))
    })
}

impl Facts for KubeFacts {
    fn version(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async move { self.client.version().await.map_err(|e| e.to_string()) })
    }

    /// A check pod as the probes make them: a directory of the volume and
    /// its log, the agent's image, no authority (none is needed for a pod
    /// that is never made).
    fn good_pod(&self, uid: u32) -> Result<Value, String> {
        let id = openseat_types::id::InstanceId::new();
        let key = format!("{}{id}", super::probes::CHECK_DIR_PREFIX);
        let log = super::kind::log_dir(&self.layout, &id);
        let plan = PodPlan {
            name: crate::remote::cluster::pod_name(id.as_str()),
            instance_id: id.to_string(),
            labels: std::collections::BTreeMap::new(),
            nonce: String::new(),
            installation: String::new(),
            authorities: Vec::new(),
            uid,
            command: vec!["probe".to_owned()],
            workdir: "/tmp".into(),
            app_socket: self.layout.instance_socket(&id),
            run_dir: self.layout.instance_run_dir(&id),
            log_dir: log.clone(),
            shape: PodShape {
                containers: Vec::new(),
                volumes: Vec::new(),
                uid,
                fixed: std::collections::BTreeMap::new(),
            },
            expected: Expected::default(),
            content: Some(Arc::new(Content {
                kind: PodKind::Check,
                space: String::new(),
                version: String::new(),
                network_open: false,
                spec_hash: String::new(),
                image: self.settings.agent_image.clone(),
                memory_bytes: super::probes::PROBE_MEMORY_BYTES,
                cpu_millis: 500,
                mounts: vec![
                    Mount::environment(&key, &self.layout.environment(&key)),
                    Mount::instance_log(id.as_str(), &log),
                ],
                proxy_port: None,
            })),
        };
        super::pod::build(&self.settings, &plan).map_err(|e| e.0)
    }

    fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun> {
        Box::pin(async move {
            match self.client.create_pod(pod, true).await {
                Ok(admitted) => DryRun::Admitted(admitted),
                Err(ApiError::Refused {
                    refusal: Refusal::Forbidden,
                    message,
                    ..
                }) => DryRun::Refused(message),
                Err(e) => DryRun::Unknown(e.to_string()),
            }
        })
    }

    fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move {
            let path = format!(
                "/apis/networking.k8s.io/v1/namespaces/{}/networkpolicies",
                self.settings.namespace
            );
            let listed = self
                .client
                .list(&path, "")
                .await
                .map_err(|e| e.to_string())?;
            if !listed.complete {
                return Err("the list of network policies is not complete".to_owned());
            }
            Ok(listed.items)
        })
    }

    fn name_service(&self) -> Option<SocketAddr> {
        name_server(&std::fs::read_to_string("/etc/resolv.conf").ok()?)
    }
}

/// What piece 6.1-D2 adds to a backend: its protections and its images.
pub struct Examiner {
    pub protect: Protect,
    pub images: super::images::Images,
}

impl Examiner {
    /// `entry` is every setting of the backend that could change an
    /// answer of the probes, as bytes: an input of the record (C46).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        facts: Arc<dyn Facts>,
        probes: Arc<dyn PodProbes>,
        settings: &Settings,
        space_uids: (u32, u32),
        build_uids: (u32, u32),
        images: Vec<openseat_types::config::ImageConfig>,
    ) -> Examiner {
        let uids = BuildUids::new(build_uids);
        let entry = format!("{settings:?} {space_uids:?} {build_uids:?} {images:?}").into_bytes();
        Examiner {
            protect: Protect::new(
                facts,
                probes.clone(),
                uids.clone(),
                &settings.apparmor_profile,
                space_uids,
                entry,
            ),
            images: super::images::Images::new(images, probes, uids, &settings.architecture),
        }
    }
}

impl Examiner {
    /// The examiner of a backend on a cluster: the facts over its API and
    /// the probe pods over its cluster.
    pub fn on_cluster(
        on: &super::kind::OnCluster,
        layout: &Layout,
        creds: &crate::remote::authority::HubCredentials,
        cfg: &crate::remote::machine::RemoteConfig,
    ) -> Examiner {
        let settings = on.cluster.settings().clone();
        let cluster: Arc<dyn crate::remote::cluster::Cluster> = on.cluster.clone();
        let mut runner = super::probes::PodRunner::new(
            cluster,
            creds.clone(),
            layout.clone(),
            &cfg.backend,
            &cfg.installation,
            &cfg.owner_name,
            super::probes::Shape::Pods {
                settings: Box::new(settings.clone()),
                hub_uid: on.hub_uid,
            },
        );
        runner.startup = cfg.startup_timeout;
        runner.poll = cfg.poll;
        let facts = KubeFacts::new(
            on.cluster.client().clone(),
            settings.clone(),
            layout.clone(),
        );
        Examiner::new(
            Arc::new(facts),
            Arc::new(runner),
            &settings,
            on.space_uids,
            on.build_uids,
            on.images.clone(),
        )
    }

    /// The user ids the open rows of builds hold (C18): no probe pod is
    /// given one of them.
    pub async fn held_build_uids(&self, remote: &crate::remote::machine::Remote) -> BTreeSet<u32> {
        let backend = remote.config().backend.clone();
        match remote.records().list(Some(&backend), true).await {
            Ok(rows) => rows
                .iter()
                .filter(|row| row.kind == openseat_types::remote::RemoteKind::Build)
                .filter_map(|row| u32::try_from(row.uid).ok())
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "the rows of builds could not be read for their user ids");
                BTreeSet::new()
            }
        }
    }

    /// The plan of an instance's pod with what the examinations expect of
    /// it: the image by the reference it was examined under, the id it
    /// must report (C58), and the AppArmor label (C49 (5)).
    pub async fn plan_examined(
        &self,
        backend: &super::kind::KubernetesBackend,
        spec: &openseat_types::spec::InstanceSpec,
    ) -> openseat_types::error::Result<PodPlan> {
        let refusal = |why: &'static str, detail: String| {
            crate::error::mark_not_started(Error::new(
                crate::remote::machine::reason_code(why),
                format!("{why}: {detail}"),
            ))
        };
        // A spec names its image by the id the Hub recorded; a pod names
        // it by the operator's reference.
        let named = spec.image.as_deref().filter(|i| !i.is_empty());
        let known = named.and_then(|named| self.images.reference_of(named).ok());
        let renamed = match (&known, named) {
            (Some((reference, _)), Some(named)) if reference != named => {
                let mut renamed = spec.clone();
                renamed.image = Some(reference.clone());
                Some(renamed)
            }
            _ => None,
        };
        let mut plan = backend.pod_plan(renamed.as_ref().unwrap_or(spec)).await?;
        if plan.content.is_none() {
            // The tests' host pods have neither an image nor a profile.
            return Ok(plan);
        }
        let Some((_, Some(image_id))) = known else {
            return Err(refusal(
                reason::IMAGE_MISSING,
                "no check pod has examined the instance's image on this backend, so its id \
                 is not known"
                    .to_owned(),
            ));
        };
        plan.expected.image_id = Some(image_id);
        let Some((label, stacked, mode)) = self.protect.expected_label() else {
            return Err(refusal(
                reason::RUNTIME_UNAVAILABLE,
                "no probe pod has reported the AppArmor label of the runtime's default \
                 profile, which every pod must report"
                    .to_owned(),
            ));
        };
        plan.expected.apparmor = Some(label);
        plan.expected.apparmor_stacked = stacked;
        plan.expected.apparmor_mode = mode;
        Ok(plan)
    }
}
