//! The protections and the images of the `kubernetes` kind (stage 6,
//! piece 6.1-D2; C18, C19, C41, C46, C49, C57, C58).
//!
//! No cluster is needed, and none was asked. Three stand-ins answer:
//!
//! * a scripted world ([`World`]) that answers each probe of a probe pod
//!   as the launcher of a pod answers it, in the shape the design's
//!   experiments recorded (U-E2, U-E3, U-E6, U-E8), for a cluster whose
//!   rules are in force and for one where a given rule is not;
//! * the stand-in for the API (`support/kube_api.rs`), for the dry runs
//!   over the client;
//! * the tests' cluster of host processes (feature `host-pod`), for the
//!   probe pods' own life: a real agent and a real launcher.
//!
//! What only a cluster can show is in
//! `tests/cluster/kubernetes/protections-tests.sh`.

#[path = "support/kube.rs"]
mod kube;
#[path = "support/kube_api.rs"]
mod kube_api;

use openseat_exec::backend::{
    BoxFuture, Capabilities, Established, LastEstablished, Protection, ProtectionReport,
};
use openseat_exec::kubernetes::identity::BuildUids;
use openseat_exec::kubernetes::images::{Images, exec_format_refused};
use openseat_exec::kubernetes::pod::{PodKind, build};
use openseat_exec::kubernetes::probes::{
    MARKER, Opened, PodProbes, ProbeFault, ProbePod, ProbeRun, Work,
};
use openseat_exec::kubernetes::protect::{
    Admission, DryRun, Facts, KubeFacts, Protect, admission_cases, probe_admission, recorded_label,
    settled,
};
use openseat_exec::remote::cluster::{APPARMOR_STACKED, Expected, Terminated};
use openseat_exec::remote::machine::reason;
use openseat_types::api::images::ImageState;
use openseat_types::config::ImageConfig;
use openseat_types::error::ErrorCode;
use openseat_types::helper_protocol::ProbeOutcome;
use openseat_types::id::InstanceId;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SPACE_UIDS: (u32, u32) = (100_000, 165_535);
const BUILD_UIDS: (u32, u32) = (170_000, 170_999);
const NAME_SERVICE: &str = "127.0.0.1:53";
const IMAGE_ID: &str = "sha256:b116e1f5a0c9d4e2a7b3c8d6e5f40112233445566778899aabbccddeeff00112";
const INDEX: &str = "registry.example.com/apps/python@sha256:1111111111111111111111111111111111111111111111111111111111111111";
const PLATFORM: &str = "registry.example.com/apps/python@sha256:2222222222222222222222222222222222222222222222222222222222222222";
const OTHER_ARCH: &str = "registry.example.com/apps/python@sha256:3333333333333333333333333333333333333333333333333333333333333333";

/// What a check pod of one image shows.
#[derive(Clone, Default)]
struct Shown {
    id: Option<String>,
    field: Option<String>,
    /// The launcher's own exec failed with this errno.
    exec_failed: Option<String>,
    answer: Option<Value>,
}

/// A cluster as the probes see it.
#[derive(Clone)]
struct World {
    version: String,
    policies: Vec<Value>,
    /// The admission rules refuse a pod that breaks one.
    rules: bool,
    /// The API answers dry runs at all.
    api: bool,
    /// A network plug-in enforces the policies.
    network: bool,
    /// The application sees the agent's processes (a negative case of
    /// C49 that passes).
    agent_visible: bool,
    /// A workload cannot signal its own child.
    signals_refused: bool,
    /// The launcher is refused the signal of a stop.
    stop_refused: bool,
    /// Another pod's directory can be read.
    files_open: bool,
    label: String,
    images: BTreeMap<String, Shown>,
    /// The first probe pod cannot be made.
    fault: Option<ProbeFault>,
    opened: Vec<ProbePod>,
    dry_runs: usize,
}

impl World {
    fn sound() -> World {
        World {
            version: "v1.37.0".to_owned(),
            policies: vec![json!({
                "metadata": {"name": "openseat-content", "uid": "p-1", "generation": 1},
                "spec": {"egress": [{"to": [{"ipBlock": {
                    "cidr": "0.0.0.0/0", "except": ["198.51.100.0/24"]}}]}]},
            })],
            rules: true,
            api: true,
            network: true,
            agent_visible: false,
            signals_refused: false,
            stop_refused: false,
            files_open: false,
            label: "openseat-content-1".to_owned(),
            images: BTreeMap::new(),
            fault: None,
            opened: Vec::new(),
            dry_runs: 0,
        }
    }
}

#[derive(Clone)]
struct Scripted(Arc<Mutex<World>>);

impl Scripted {
    fn new(world: World) -> Scripted {
        Scripted(Arc::new(Mutex::new(world)))
    }
    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
    fn good(&self) -> Value {
        build(&kube::settings(), &kube::plan(PodKind::Check)).unwrap()
    }
    /// What the launcher of `pod` answers to one probe.
    fn answer(&self, world: &World, pod: &ProbePod, probe: &[String]) -> Value {
        let mode = probe[0].as_str();
        let refused =
            |target: &str, errno: &str| json!({"target": target, "ok": false, "errno_name": errno});
        let done = |target: &str| json!({"target": target, "ok": true});
        let own = self
            .place(&pod.id)
            .join(MARKER)
            .to_string_lossy()
            .into_owned();
        let mut answer = match mode {
            "ids" => json!({"uid": pod.uid, "gid": 99_000}),
            "procs" => {
                let mut list = vec![json!({"pid": 1, "name": "openseat-launcher"})];
                if world.agent_visible {
                    list.push(json!({"pid": 7, "name": "openseat-agent"}));
                }
                json!({"count": list.len(), "own_pid": 1, "processes": list})
            }
            "userns" => json!({"results": [refused("unshare(CLONE_NEWUSER)", "EPERM")]}),
            "open" => json!({"results": probe[1..].iter().map(|t| {
                if *t == own || (world.files_open && t.ends_with(MARKER)) {
                    done(t)
                } else {
                    refused(t, "EACCES")
                }
            }).collect::<Vec<_>>()}),
            "write" => {
                json!({"results": probe[1..].iter().map(|t| refused(t, "EROFS")).collect::<Vec<_>>()})
            }
            "signal" if world.signals_refused => {
                json!({"term": {"target": "child", "ok": false, "errno_name": "EACCES"}})
            }
            "signal" => json!({"term": {"target": "child", "ok": true}, "ended_by": 15}),
            "net" => json!({"results": probe[1..].iter().map(|t| {
                let reached = if t == NAME_SERVICE {
                    pod.network_open || !world.network
                } else {
                    !world.network
                };
                if reached { done(t) } else { refused(t, "ETIMEDOUT") }
            }).collect::<Vec<_>>()}),
            "fork" => json!({"asked": 256, "started": 256}),
            "memory" => json!({"asked_mib": 512, "reached_mib": 250,
                "oom_kill_before": 0, "oom_kill_after": 1}),
            "stay" => json!({"term_blocked": true}),
            _ => json!({}),
        };
        answer["probe"] = json!(mode);
        answer
    }
}

impl PodProbes for Scripted {
    fn place(&self, id: &InstanceId) -> PathBuf {
        PathBuf::from(format!("/volume/envs/check-{id}"))
    }
    fn volume_root(&self) -> PathBuf {
        PathBuf::from("/volume")
    }
    fn open<'a>(&'a self, pod: &'a ProbePod) -> BoxFuture<'a, Result<Opened, ProbeFault>> {
        Box::pin(async move {
            let mut world = self.world();
            if let Some(fault) = &world.fault {
                return Err(fault.clone());
            }
            world.opened.push(pod.clone());
            let port = 7000 + world.opened.len() as u16;
            let address: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            let report = json!({"apparmor": world.label, "apparmor_mode": "enforce"});
            Ok(Opened::scripted(&pod.id, Some(address), report))
        })
    }
    fn finish<'a>(&'a self, pod: &'a ProbePod, _opened: Opened) -> BoxFuture<'a, ProbeRun> {
        Box::pin(async move {
            let world = self.world().clone();
            let mut run = ProbeRun {
                gone: true,
                ..ProbeRun::default()
            };
            match &pod.work {
                Work::Probes(probes) => {
                    run.answers = probes.iter().map(|p| self.answer(&world, pod, p)).collect();
                    if pod.stop {
                        let refused = if world.stop_refused {
                            json!([{"signal": "KILL", "errno": "EPERM"}])
                        } else {
                            json!([])
                        };
                        run.stop = Some(json!({"type": "stopped", "term_sent": true,
                            "kill_sent": true, "ended": !world.stop_refused, "refused": refused}));
                    }
                    if probes.iter().any(|p| p[0] == "memory") {
                        run.terminated = Some(Terminated {
                            code: 137,
                            reason: "OOMKilled".to_owned(),
                            finished_ms: 0,
                        });
                    }
                }
                Work::Launcher(_) => {
                    let shown = world
                        .images
                        .get(pod.image.as_deref().unwrap_or(""))
                        .cloned()
                        .unwrap_or_default();
                    run.image_id = shown.id;
                    run.image_field = shown.field;
                    run.answers = shown.answer.into_iter().collect();
                    if let Some(errno) = shown.exec_failed {
                        run.fault = (errno == "ENOEXEC").then(|| {
                            ProbeFault::new(reason::IMAGE_WRONG_PLATFORM, "exec format error")
                        });
                        run.exec_failed = Some(errno);
                    }
                }
            }
            run
        })
    }
    fn offer_wrong_agent<'a>(
        &'a self,
        _of: &'a Opened,
        _to: SocketAddr,
    ) -> BoxFuture<'a, (ProbeOutcome, String)> {
        Box::pin(async {
            (
                ProbeOutcome::Refused,
                "the certificate names another instance".to_owned(),
            )
        })
    }
    fn sweep(&self) -> BoxFuture<'_, Result<usize, String>> {
        Box::pin(async { Ok(0) })
    }
    fn check_pod_uids(&self) -> BoxFuture<'_, Result<BTreeSet<u32>, String>> {
        Box::pin(async { Ok(BTreeSet::new()) })
    }
}

impl Facts for Scripted {
    fn version(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async { Ok(self.world().version.clone()) })
    }
    fn good_pod(&self, _uid: u32) -> Result<Value, String> {
        Ok(self.good())
    }
    fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun> {
        Box::pin(async move {
            let mut world = self.world();
            world.dry_runs += 1;
            if !world.api {
                DryRun::Unknown("the API did not answer".to_owned())
            } else if *pod == self.good() || !world.rules {
                DryRun::Admitted(pod.clone())
            } else {
                DryRun::Refused("ValidatingAdmissionPolicy 'openseat-content' denied".to_owned())
            }
        })
    }
    fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async { Ok(self.world().policies.clone()) })
    }
    fn name_service(&self) -> Option<SocketAddr> {
        NAME_SERVICE.parse().ok()
    }
}

fn protect_of(scripted: &Scripted, profile: &str, entry: &str) -> Protect {
    Protect::new(
        Arc::new(scripted.clone()),
        Arc::new(scripted.clone()),
        BuildUids::new(BUILD_UIDS),
        profile,
        SPACE_UIDS,
        entry.as_bytes().to_vec(),
    )
}

async fn established(world: World) -> (Scripted, Protect) {
    let scripted = Scripted::new(world);
    let protect = protect_of(&scripted, "openseat-content-1", "entry");
    protect.establish(&BTreeSet::new()).await;
    (scripted, protect)
}

fn report(reports: &[ProtectionReport], protection: Protection) -> &ProtectionReport {
    reports.iter().find(|r| r.protection == protection).unwrap()
}

fn record(protect: &Protect) -> LastEstablished {
    let mut capabilities = Capabilities::uniform("kubernetes", &Established::Tested);
    capabilities.protections = protect.protections();
    LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: protect.kind_version(),
        capabilities,
    }
}

/// [Proof] On a cluster whose rules are in force every protection of the
/// three columns is present but `resource_limits`, which is partial, and
/// what follows from the rows; content is not refused; each attempt is
/// listed; the five pods ran under four ids of `build_uids`, the two
/// builds under two.
#[tokio::test]
async fn with_every_rule_in_force_the_protections_are_present_and_limits_partial() {
    let (scripted, protect) = established(World::sound()).await;
    let reports = protect.protections();
    for protection in [
        Protection::FsIsolation,
        Protection::DistinctIdentity,
        Protection::PeerIsolation,
        Protection::NetworkPolicy,
    ] {
        let r = report(&reports, protection);
        assert!(
            r.instances == Established::Tested
                && r.builds == Established::Tested
                && r.runs == Established::Tested,
            "{r:?}"
        );
    }
    let limits = report(&reports, Protection::ResourceLimits);
    for column in [&limits.instances, &limits.builds, &limits.runs] {
        let Established::Partial { limit } = column else {
            panic!("{limits:?}");
        };
        assert!(limit.contains("number of processes"), "{limit}");
        assert!(limit.contains("all 256 processes"), "{limit}");
    }
    let lasting = report(&reports, Protection::SurvivesHubRestart);
    assert!(matches!(lasting.instances, Established::Derived { .. }));
    assert!(matches!(lasting.builds, Established::Pending { .. }));
    assert!(settled(&reports));
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());

    let attempts = protect.attempts().unwrap();
    assert!(attempts.iter().all(|a| a.outcome == ProbeOutcome::Refused));
    for name in [
        "admission-uid-outside-ranges",
        "admission-host-path",
        "admission-apparmor",
        "instances-a-user-namespace",
        "instances-a-other-directory",
        "instances-a-name-service",
        "instances-b-hub-listener",
        "builds-a-other-agent",
        "runs-a-instance-agent",
        "instances-wrong-agent",
        "instances-a-memory",
    ] {
        assert!(attempts.iter().any(|a| a.name == name), "no `{name}`");
    }

    let world = scripted.world();
    let pods: BTreeMap<&str, &ProbePod> =
        world.opened.iter().map(|p| (p.name.as_str(), p)).collect();
    assert_eq!(pods.len(), 5);
    assert_ne!(pods["builds-a"].uid, pods["builds-b"].uid);
    assert_eq!(pods["runs-a"].uid, pods["instances-a"].uid);
    assert!(
        world
            .opened
            .iter()
            .all(|p| (BUILD_UIDS.0..=BUILD_UIDS.1).contains(&p.uid) && p.image.is_none())
    );
    assert!(!pods["instances-a"].network_open && pods["instances-b"].network_open);
    drop(world);
    // The ids are free again: the pods were shown gone.
    assert!(protect.build_uids().held().is_empty());

    let version = protect.kind_version();
    assert!(
        version.starts_with("kubernetes v1.37.0; inputs "),
        "{version}"
    );
    assert_eq!(
        recorded_label(&version),
        Some(("openseat-content-1".to_owned(), "enforce".to_owned()))
    );
}

/// [Proof] Without a plug-in that enforces network policies
/// `network_policy` is missing, with the attempt that succeeded as its
/// reason, and the backend starts no content.
#[tokio::test]
async fn without_an_enforcing_plug_in_network_policy_is_missing() {
    let mut world = World::sound();
    world.network = false;
    let (_, protect) = established(world).await;
    let reports = protect.protections();
    let network = report(&reports, Protection::NetworkPolicy);
    let Established::Missing { reason } = &network.instances else {
        panic!("{network:?}");
    };
    assert!(
        reason.contains("name service") || reason.contains("listener"),
        "{reason}"
    );
    assert!(matches!(network.builds, Established::Missing { .. }));
    assert!(matches!(network.runs, Established::Missing { .. }));
    // What does not rest on the network is as it was.
    assert_eq!(
        report(&reports, Protection::FsIsolation).instances,
        Established::Tested
    );
    assert!(!settled(&reports));
    let refusal = protect.refusal().unwrap();
    assert_eq!(refusal.code, ErrorCode::IsolationProtectionMissing);
    assert!(refusal.message.contains("network_policy"), "{refusal}");
}

/// [Proof] A rule removed makes `fs_isolation` and `distinct_identity`
/// missing at the housekeeping's next probe, with the design's reason,
/// and a rule that is back makes them present again. Before the interval
/// is over the housekeeping asks nothing.
#[tokio::test]
async fn a_rule_removed_makes_both_protections_missing_within_the_interval() {
    let scripted = Scripted::new(World::sound());
    let mut protect = protect_of(&scripted, "openseat-content-1", "entry");
    protect.establish(&BTreeSet::new()).await;
    assert!(protect.refusal().is_none());
    let asked = scripted.world().dry_runs;
    assert_eq!(asked, 1 + admission_cases(&scripted.good(), 65_533).len());

    // The interval is five minutes: nothing is asked before.
    scripted.world().rules = false;
    protect.housekeep().await;
    assert_eq!(scripted.world().dry_runs, asked);
    assert!(protect.refusal().is_none());

    protect.admission_every = Duration::ZERO;
    protect.housekeep().await;
    let reports = protect.protections();
    for protection in [Protection::FsIsolation, Protection::DistinctIdentity] {
        let r = report(&reports, protection);
        for column in [&r.instances, &r.builds, &r.runs] {
            let Established::Missing { reason } = column else {
                panic!("{r:?}");
            };
            assert!(
                reason.contains("the content namespace is not constrained")
                    && reason.contains("can read every space's files"),
                "{reason}"
            );
        }
    }
    assert_eq!(
        report(&reports, Protection::PeerIsolation).instances,
        Established::Tested
    );
    let refusal = protect.refusal().unwrap();
    assert_eq!(refusal.code, ErrorCode::IsolationProtectionMissing);
    assert!(
        protect
            .attempts()
            .unwrap()
            .iter()
            .any(|a| a.name.starts_with("admission-") && a.outcome == ProbeOutcome::Allowed)
    );
    // No probe pod was made for it.
    assert_eq!(scripted.world().opened.len(), 5);

    // An API that does not answer keeps the last answer.
    scripted.world().api = false;
    protect.housekeep().await;
    assert!(protect.refusal().is_some());
    scripted.world().api = true;
    scripted.world().rules = true;
    protect.housekeep().await;
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());
}

/// At a start too: with a rule not in force no probe pod is made, and
/// with the rules not probed nothing is taken as established.
#[tokio::test]
async fn with_the_rules_not_in_force_or_not_probed_no_probe_pod_is_made() {
    let mut world = World::sound();
    world.rules = false;
    let (scripted, protect) = established(world).await;
    assert!(scripted.world().opened.is_empty());
    let reports = protect.protections();
    assert!(matches!(
        report(&reports, Protection::FsIsolation).instances,
        Established::Missing { .. }
    ));
    assert!(matches!(
        report(&reports, Protection::PeerIsolation).instances,
        Established::Pending { .. }
    ));

    let mut world = World::sound();
    world.api = false;
    let (scripted, protect) = established(world).await;
    assert!(scripted.world().opened.is_empty());
    assert!(matches!(
        report(&protect.protections(), Protection::DistinctIdentity).instances,
        Established::Pending { .. }
    ));
    assert!(protect.refusal().is_some());
}

/// [Proof] The record is taken only when every input is what it was, and
/// never one with an answer that was missing or pending (C46). A record
/// that is taken runs the dry runs and no probe pod.
#[tokio::test]
async fn the_record_is_not_reused_when_an_input_changes() {
    let (scripted, first) = established(World::sound()).await;
    let last = record(&first);

    // A new process with the same inputs takes it.
    let again = protect_of(&scripted, "openseat-content-1", "entry");
    assert!(again.establish_needed(None).await, "no record: probe");
    assert!(!again.establish_needed(Some(last.clone())).await);
    let before = scripted.world().opened.len();
    again.establish(&BTreeSet::new()).await;
    assert_eq!(scripted.world().opened.len(), before, "no probe pod");
    assert!(again.refusal().is_none());
    assert_eq!(again.kind_version(), last.kind_version);
    assert_eq!(again.protections(), first.protections());
    assert!(again.attempts().is_none(), "nothing was attempted by pods");
    // The admission rules are probed all the same.
    scripted.world().rules = false;
    let third = protect_of(&scripted, "openseat-content-1", "entry");
    assert!(!third.establish_needed(Some(last.clone())).await);
    third.establish(&BTreeSet::new()).await;
    assert!(third.refusal().is_some());
    scripted.world().rules = true;

    // Each input, changed alone.
    let other_entry = protect_of(&scripted, "openseat-content-1", "entry with another image");
    assert!(other_entry.establish_needed(Some(last.clone())).await);
    let mut hub = last.clone();
    hub.hub_version = "0.0.0-other".to_owned();
    assert!(again.establish_needed(Some(hub)).await);
    let mut kind = last.clone();
    kind.capabilities.kind = "podman".to_owned();
    assert!(again.establish_needed(Some(kind)).await);
    scripted.world().version = "v1.38.0".to_owned();
    assert!(again.establish_needed(Some(last.clone())).await);
    scripted.world().version = "v1.37.0".to_owned();
    scripted.world().policies[0]["metadata"]["generation"] = json!(2);
    assert!(again.establish_needed(Some(last.clone())).await);
    scripted.world().policies[0]["metadata"]["generation"] = json!(1);
    scripted.world().policies.clear();
    assert!(again.establish_needed(Some(last.clone())).await);
    *scripted.world() = World::sound();
    assert!(!again.establish_needed(Some(last.clone())).await);

    // Never a record with an answer that was missing, pending or unknown.
    for state in [
        Established::missing("a probe succeeded"),
        Established::pending("a probe gave no answer"),
    ] {
        let mut open = last.clone();
        open.capabilities.protections[0].builds = state;
        assert!(again.establish_needed(Some(open)).await);
    }
    let mut world = World::sound();
    world.network = false;
    let (scripted, missing) = established(world).await;
    let last = record(&missing);
    let again = protect_of(&scripted, "openseat-content-1", "entry");
    assert!(again.establish_needed(Some(last)).await);

    // Under the runtime's default profile the label is part of the
    // record: one without it is not taken.
    let mut world = World::sound();
    world.label = "cri-containerd.apparmor.d".to_owned();
    let scripted = Scripted::new(world);
    let first = protect_of(&scripted, "runtime-default", "entry");
    assert!(first.expected_label().is_none(), "nothing reported yet");
    first.establish(&BTreeSet::new()).await;
    let last = record(&first);
    assert_eq!(
        first.expected_label(),
        Some((
            "cri-containerd.apparmor.d".to_owned(),
            false,
            Some("enforce".to_owned())
        ))
    );
    let again = protect_of(&scripted, "runtime-default", "entry");
    assert!(!again.establish_needed(Some(last.clone())).await);
    assert_eq!(again.expected_label(), first.expected_label());
    let mut bare = last;
    bare.kind_version = bare
        .kind_version
        .split("; apparmor")
        .next()
        .unwrap()
        .to_owned();
    let again = protect_of(&scripted, "runtime-default", "entry");
    assert!(again.establish_needed(Some(bare)).await);
}

/// [Proof] Under a profile that refuses the signals a content pod needs,
/// the backend starts no content and says why (C49 (6), positive cases):
/// a workload that cannot signal its own child, and a launcher that is
/// refused the signal of a stop.
#[tokio::test]
async fn a_profile_that_refuses_signals_starts_no_content_and_says_why() {
    let mut world = World::sound();
    world.signals_refused = true;
    let (_, protect) = established(world).await;
    let refusal = protect.refusal().unwrap();
    assert_eq!(
        refusal.code,
        ErrorCode::BackendRuntimeUnavailable,
        "{refusal}"
    );
    assert!(
        refusal.message.contains("backend.runtime_unavailable")
            && refusal
                .message
                .contains("AppArmor profile `openseat-content-1`")
            && refusal.message.contains("cannot signal its own child"),
        "{refusal}"
    );
    assert!(openseat_exec::error::refused_before_start(&refusal));

    let mut world = World::sound();
    world.stop_refused = true;
    let (_, protect) = established(world).await;
    let refusal = protect.refusal().unwrap();
    assert_eq!(
        refusal.code,
        ErrorCode::BackendRuntimeUnavailable,
        "{refusal}"
    );
    assert!(
        refusal
            .message
            .contains("refused the signal that ends its workload"),
        "{refusal}"
    );
}

/// [Proof] If a negative case passes, the backend starts no content: the
/// agent's processes seen from the application's container, or another
/// pod's directory read.
#[tokio::test]
async fn a_negative_case_that_passes_starts_no_content() {
    let mut world = World::sound();
    world.agent_visible = true;
    let (_, protect) = established(world).await;
    let reports = protect.protections();
    let identity = report(&reports, Protection::DistinctIdentity);
    let Established::Missing { reason } = &identity.instances else {
        panic!("{identity:?}");
    };
    assert!(
        reason.contains("the agent's processes are visible"),
        "{reason}"
    );
    let refusal = protect.refusal().unwrap();
    assert_eq!(refusal.code, ErrorCode::IsolationProtectionMissing);
    assert!(refusal.message.contains("distinct_identity"), "{refusal}");

    let mut world = World::sound();
    world.files_open = true;
    let (_, protect) = established(world).await;
    assert!(matches!(
        report(&protect.protections(), Protection::FsIsolation).builds,
        Established::Missing { .. }
    ));
    assert!(protect.refusal().is_some());
}

/// A probe pod the cluster cannot run leaves everything pending, and the
/// refusal carries the cluster's reason.
#[tokio::test]
async fn a_probe_pod_that_cannot_run_leaves_everything_pending() {
    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::RUNTIME_UNAVAILABLE,
        "the pod did not start in time",
    ));
    let (_, protect) = established(world).await;
    let reports = protect.protections();
    assert!(matches!(
        report(&reports, Protection::FsIsolation).instances,
        Established::Pending { .. }
    ));
    assert!(!settled(&reports));
    let refusal = protect.refusal().unwrap();
    assert_eq!(refusal.code, ErrorCode::BackendRuntimeUnavailable);
    assert!(
        refusal.message.contains("did not start in time"),
        "{refusal}"
    );
}

/// [Proof, C49 (5)] A pod that reports another AppArmor label than the
/// expected one differs; the form stacked with `unconfined` is the same
/// profile only for a named profile, and the mode must be the expected.
#[test]
fn another_apparmor_label_is_a_difference() {
    let named = Expected {
        apparmor: Some("openseat-content-1".to_owned()),
        apparmor_stacked: true,
        apparmor_mode: Some("enforce".to_owned()),
        ..Expected::default()
    };
    assert!(
        named
            .apparmor_is(Some("openseat-content-1"), Some("enforce"))
            .is_ok()
    );
    let stacked = format!("openseat-content-1{APPARMOR_STACKED}");
    assert!(named.apparmor_is(Some(&stacked), Some("enforce")).is_ok());
    for (label, mode) in [
        ("unconfined", ""),
        ("cri-containerd.apparmor.d", "enforce"),
        ("openseat-content-1", "complain"),
        ("openseat-content-10", "enforce"),
        ("", ""),
    ] {
        let why = named.apparmor_is(Some(label), Some(mode)).unwrap_err();
        assert!(why.contains("AppArmor"), "{why}");
    }
    let default = Expected {
        apparmor: Some("cri-containerd.apparmor.d".to_owned()),
        apparmor_stacked: false,
        apparmor_mode: Some("enforce".to_owned()),
        ..Expected::default()
    };
    assert!(
        default
            .apparmor_is(Some("cri-containerd.apparmor.d"), Some("enforce"))
            .is_ok()
    );
    let stacked = format!("cri-containerd.apparmor.d{APPARMOR_STACKED}");
    assert!(
        default
            .apparmor_is(Some(&stacked), Some("enforce"))
            .is_err()
    );
    // A report without a label is not the expected one.
    assert!(named.apparmor_is(None, None).is_err());
    // Nothing expected, nothing compared.
    assert!(
        Expected::default()
            .apparmor_is(Some("anything"), None)
            .is_ok()
    );
}

/// [Proof, C58] A later pod whose status names another image id than the
/// one the image was examined with has a changed image; a pod that names
/// none yet has not.
#[test]
fn another_image_id_is_a_changed_image() {
    let expected = Expected {
        image_id: Some(IMAGE_ID.to_owned()),
        ..Expected::default()
    };
    assert!(expected.image_changed(Some(IMAGE_ID)).is_none());
    assert!(expected.image_changed(None).is_none());
    let other = IMAGE_ID.replace("b116", "c227");
    let why = expected.image_changed(Some(&other)).unwrap();
    assert!(why.contains("sha256:"), "{why}");
    assert!(Expected::default().image_changed(Some(&other)).is_none());
}

fn image(name: &str, reference: &str) -> ImageConfig {
    toml::from_str(&format!("name = \"{name}\"\nreference = \"{reference}\"")).unwrap()
}

fn images_of(scripted: &Scripted, configured: Vec<ImageConfig>) -> Images {
    Images::new(
        configured,
        Arc::new(scripted.clone()),
        BuildUids::new(BUILD_UIDS),
        "amd64",
    )
}

fn selftest() -> Value {
    json!({"os_release": {"ID": "debian", "VERSION_ID": "13"}, "interpreters": [], "tools": []})
}

/// [Proof, C58] An index digest and a platform digest of one image record
/// the same id, whichever was pulled first: the id is the status's
/// `image` field, which U-E8 saw stable, and `imageID`, which it saw
/// depend on the pull order, is not read.
#[tokio::test]
async fn an_index_digest_and_a_platform_digest_record_the_same_id() {
    // The pod's status as U-E8 recorded it, in both orders of pulling:
    // `imageID` names whichever reference pulled first.
    let mut ids = BTreeSet::new();
    for pulled_first in [INDEX, PLATFORM] {
        for reference in [INDEX, PLATFORM] {
            let mut pod = kube::fixture("pod-running.json");
            let statuses = pod["status"]["containerStatuses"].as_array_mut().unwrap();
            let app = statuses.iter_mut().find(|s| s["name"] == "app").unwrap();
            app["image"] = json!(IMAGE_ID);
            app["imageID"] = json!(pulled_first);
            pod["spec"]["containers"][1]["image"] = json!(reference);
            let read = openseat_exec::kubernetes::mapping::pod_of(&pod, 7443).unwrap();
            ids.insert(read.image_id.unwrap());
        }
    }
    assert_eq!(ids.into_iter().collect::<Vec<_>>(), [IMAGE_ID]);

    let shown = Shown {
        id: Some(IMAGE_ID.to_owned()),
        answer: Some(selftest()),
        ..Shown::default()
    };
    let mut world = World::sound();
    world.images.insert(INDEX.to_owned(), shown.clone());
    world.images.insert(PLATFORM.to_owned(), shown);
    let scripted = Scripted::new(world);
    let images = images_of(
        &scripted,
        vec![image("by-index", INDEX), image("by-platform", PLATFORM)],
    );
    // Listing starts no pod and decides nothing.
    let listed = images.listed();
    assert!(
        listed
            .iter()
            .all(|i| !i.examined && i.undecided && i.id.is_none())
    );
    assert!(scripted.world().opened.is_empty());

    let found = images.examine().await;
    assert_eq!(found.len(), 2);
    for one in &found {
        assert_eq!(one.id.as_deref(), Some(IMAGE_ID), "{one:?}");
        assert_eq!(one.state, ImageState::Usable, "{one:?}");
        assert!(one.examined && !one.undecided);
        let platform = one.platform.as_ref().unwrap();
        assert_eq!(
            (platform.os.as_str(), platform.arch.as_str()),
            ("debian", "x86_64")
        );
    }
    assert_eq!(images.ids(), [IMAGE_ID]);
    // The check pods: the image as the application's, the launcher's
    // self-test as the workload, an id of `build_uids`.
    let world = scripted.world();
    assert_eq!(world.opened.len(), 2);
    for pod in &world.opened {
        assert!(matches!(&pod.work, Work::Launcher(args) if args[0] == "selftest"));
        assert!(pod.image.is_some() && (BUILD_UIDS.0..=BUILD_UIDS.1).contains(&pod.uid));
    }
    drop(world);
    // A spec names its image by the recorded id, a name or a reference.
    let (reference, id) = images.reference_of(IMAGE_ID).unwrap();
    assert_eq!((reference.as_str(), id.as_deref()), (INDEX, Some(IMAGE_ID)));
    assert_eq!(images.reference_of("by-platform").unwrap().0, PLATFORM);
    assert!(
        images
            .reference_of("registry.example.com/other@sha256:00")
            .is_err()
    );
    // Examined once for each process.
    images.examine().await;
    assert_eq!(scripted.world().opened.len(), 2);
    images.forget();
    images.examine().await;
    assert_eq!(scripted.world().opened.len(), 4);
}

/// [Proof, C58] A manifest of another architecture is
/// `backend.image_wrong_platform`: the launcher's own exec format error,
/// or a program of the image that the self-test could not execute. It is
/// decided, not tried again, and gives no usable id.
#[tokio::test]
async fn a_manifest_of_another_architecture_is_the_wrong_platform() {
    let refused = json!({"os_release": {"ID": "debian"}, "tools": [],
        "interpreters": [{"path": "/usr/bin/python3", "ran": false,
            "error": "Exec format error (os error 8)"}]});
    assert!(exec_format_refused(std::slice::from_ref(&refused)));
    assert!(!exec_format_refused(&[selftest()]));
    assert!(!exec_format_refused(&[json!({"interpreters": [
        {"path": "/usr/bin/python3", "ran": false, "error": "No such file or directory"}]})]));

    for shown in [
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            exec_failed: Some("ENOEXEC".to_owned()),
            ..Shown::default()
        },
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(refused.clone()),
            ..Shown::default()
        },
    ] {
        let mut world = World::sound();
        world.images.insert(OTHER_ARCH.to_owned(), shown);
        let scripted = Scripted::new(world);
        let images = images_of(&scripted, vec![image("arm", OTHER_ARCH)]);
        let found = images.examine().await;
        assert_eq!(found[0].state, ImageState::Unusable);
        assert!(found[0].examined && !found[0].undecided, "{:?}", found[0]);
        let why = found[0].reason.as_deref().unwrap();
        assert!(
            why.starts_with("backend.image_wrong_platform") && why.contains("amd64"),
            "{why}"
        );
        assert!(images.ids().is_empty());
        images.examine().await;
        assert_eq!(scripted.world().opened.len(), 1, "decided once");
    }
}

/// C58 (a): a node whose `image` field is not the config digest is not
/// supported: nothing is decided of the image, and it has no id.
#[tokio::test]
async fn a_status_without_an_image_id_decides_nothing() {
    let mut world = World::sound();
    world.images.insert(
        PLATFORM.to_owned(),
        Shown {
            field: Some("registry.example.com/apps/python:3".to_owned()),
            answer: Some(selftest()),
            ..Shown::default()
        },
    );
    let scripted = Scripted::new(world);
    let images = images_of(&scripted, vec![image("py", PLATFORM)]);
    let found = images.examine().await;
    assert!(
        found[0].undecided && found[0].id.is_none(),
        "{:?}",
        found[0]
    );
    assert!(
        found[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("not an image id")
    );
    // Tried again at the next examination.
    images.examine().await;
    assert_eq!(scripted.world().opened.len(), 2);
}

/// [Proof, C46] The dry runs over the client, against the stand-in for
/// the API: each breaking pod is sent with `dryRun=All` and nothing else
/// is; a `403` for each is the rules in force, and a pod the API would
/// have made names its rule. A good pod that is refused proves nothing.
#[tokio::test]
async fn the_dry_runs_go_through_the_api_and_a_403_is_a_rule_in_force() {
    use kube_api::{Api, Reply};
    use openseat_exec::kubernetes::client::{ApiClient, ApiConfig};
    let forbidden = || {
        Reply::Json(
            403,
            json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "Forbidden",
                "code": 403, "message": "pods \"p\" is forbidden: ValidatingAdmissionPolicy \
                'openseat-content' with binding 'openseat-content' denied request"})
            .to_string(),
        )
    };
    let lax = Arc::new(Mutex::new((Option::<String>::None, Option::<Value>::None)));
    let now = lax.clone();
    let api = Api::plain(move |asked, _| {
        let pod = asked.json();
        let root = pod.pointer("/spec/securityContext/runAsUser") == Some(&json!(0));
        let host_path = pod["spec"]["volumes"]
            .as_array()
            .is_some_and(|v| v.iter().any(|v| v.get("hostPath").is_some()));
        // The first pod of each probing is its control: the pod that
        // breaks no rule.
        let (lax, good) = {
            let mut now = now.lock().unwrap();
            let good = now.1.get_or_insert_with(|| pod.clone()).clone();
            (now.0.clone(), good)
        };
        match lax.as_deref() {
            Some("everything refused") => forbidden(),
            Some("root admitted") if root => Reply::Json(201, kube::admitted(&pod).to_string()),
            Some("host path dropped") if host_path => {
                let mut dropped = kube::admitted(&pod);
                for volume in dropped["spec"]["volumes"].as_array_mut().unwrap() {
                    volume.as_object_mut().unwrap().remove("hostPath");
                }
                Reply::Json(201, dropped.to_string())
            }
            _ if good == pod => Reply::Json(201, kube::admitted(&pod).to_string()),
            _ => forbidden(),
        }
    })
    .await;
    let client = Arc::new(ApiClient::new(ApiConfig {
        request_timeout: Duration::from_secs(10),
        retry: Duration::from_millis(5),
        retry_max: Duration::from_millis(20),
        ..ApiConfig::plain("127.0.0.1", api.addr.port(), "openseat-content")
    }));
    // Nothing is made on a disk for a dry run: the volume as a pod names it.
    let layout = openseat_types::paths::Layout::new(kube::DATA, "/run/openseat");
    let facts = KubeFacts::new(client, kube::settings(), layout);

    let (admission, attempts) = probe_admission(&facts, 170_000, 65_533).await;
    assert_eq!(admission, Admission::Enforced, "{attempts:?}");
    assert!(attempts.len() >= 20);
    assert!(attempts.iter().all(|a| a.outcome == ProbeOutcome::Refused));
    let asked = api.asked();
    assert_eq!(asked.len(), attempts.len() + 1);
    for one in &asked {
        assert_eq!(one.path(), "/api/v1/namespaces/openseat-content/pods");
        assert_eq!(one.query("dryRun").as_deref(), Some("All"), "never made");
        // No dry run carries a secret: the pod has no authority.
        assert!(!one.json().to_string().contains("BEGIN CERTIFICATE"));
    }

    *lax.lock().unwrap() = (Some("root admitted".to_owned()), None);
    let (admission, attempts) = probe_admission(&facts, 170_000, 65_533).await;
    assert_eq!(
        admission,
        Admission::NotEnforced(vec!["no container runs as root".to_owned()])
    );
    let open: Vec<&str> = attempts
        .iter()
        .filter(|a| a.outcome == ProbeOutcome::Allowed)
        .map(|a| a.name.as_str())
        .collect();
    assert_eq!(open, ["admission-uid-root"]);

    // A field the API dropped was not admitted: it proves nothing either
    // way.
    *lax.lock().unwrap() = (Some("host path dropped".to_owned()), None);
    let (admission, attempts) = probe_admission(&facts, 170_000, 65_533).await;
    assert_eq!(admission, Admission::Enforced);
    let dropped = attempts
        .iter()
        .find(|a| a.name == "admission-host-path")
        .unwrap();
    assert_eq!(dropped.outcome, ProbeOutcome::NotAttempted);

    // The control: a pod that breaks nothing must be admitted.
    *lax.lock().unwrap() = (Some("everything refused".to_owned()), None);
    let (admission, attempts) = probe_admission(&facts, 170_000, 65_533).await;
    assert!(matches!(admission, Admission::Unknown(_)), "{admission:?}");
    assert_eq!(attempts.len(), 1);
}
