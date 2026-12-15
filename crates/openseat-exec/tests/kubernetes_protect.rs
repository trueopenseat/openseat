//! The protections and the images of the `kubernetes` kind (stage 6,
//! piece 6.1-D2; C18, C19, C41, C46, C49, C57, C58).
//!
//! No cluster is needed, and none was asked. Three stand-ins answer:
//!
//! * a scripted world ([`World`]) that answers each probe of a probe pod
//!   as the launcher of a pod answers it, in the shape the design's
//!   experiments recorded (U-E2, U-E3, U-E6, U-E8), for a cluster whose
//!   rules are in force and for one where a given rule is not. It
//!   answers as a runtime does where that decides a verdict: a directory
//!   the runtime made as the parent of a mount opens, a connection to an
//!   address where nothing listens is refused with or without rules, and
//!   one that a rule stops times out;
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
use openseat_exec::backend::{KindReport, ReportLevel};
use openseat_exec::kubernetes::check;
use openseat_exec::kubernetes::images::{Images, exec_format_refused, program_ran};
use openseat_exec::kubernetes::pod::{PodKind, build};
use openseat_exec::kubernetes::probes::{
    MARKER, Opened, PodProbes, ProbeFault, ProbePod, ProbeRun, Work,
};
use openseat_exec::kubernetes::protect::{
    ADMISSION_UNKNOWN_MOST, Admission, Control, DryRun, Examiner, Facts, KubeFacts, MAX_RANGES,
    NamespaceSeen, Protect, RightAnswer, RightSeen, admission_cases, class_not_found, net_verdict,
    not_askable, probe_admission, range_holds, recorded_label, settled, speak_verdict,
};
use openseat_exec::kubernetes::uids::UidClaims;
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
/// The cluster's API, as a pod names it.
const API: &str = "127.0.0.1:6443";
/// The range the pods, the Hub and the API of the scripted world are in.
const CLUSTER_RANGE: &str = "127.0.0.0/8";
/// A range where nothing listens.
const EMPTY_RANGE: &str = "198.51.100.0/24";
const AGENT_ID: &str = "sha256:a9e17c0f3e9d7b4a6c8e2f1d0b3a5c7e9f1b3d5f7a9c0e2a4c6e8f0b2d4f6a80";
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
    /// The pods without the network have no route at all.
    no_route: bool,
    /// The pod with the network cannot connect to the name service.
    name_service_down: bool,
    /// The Hub cannot connect to its own listener at its address.
    hub_unreachable: bool,
    /// The Hub cannot connect to a pod's agent at its address.
    agent_unreachable: bool,
    /// Something listens in [`EMPTY_RANGE`] and answers the Hub.
    range_listens: bool,
    /// The rules let a pod with the network into [`EMPTY_RANGE`].
    range_open: bool,
    /// An agent answers a peer that has no certificate.
    agent_answers_anyone: bool,
    /// The application sees the agent's processes (a negative case of
    /// C49 that passes).
    agent_visible: bool,
    /// The probe of the processes sees none.
    no_processes: bool,
    /// A workload cannot signal its own child.
    signals_refused: bool,
    /// The launcher is refused the signal of a stop.
    stop_refused: bool,
    /// The workload of the stop's probe does not block `TERM`.
    term_not_blocked: bool,
    /// Another pod's directory can be read.
    files_open: bool,
    /// The whole volume is mounted: the Hub's marker at its root opens.
    volume_whole: bool,
    /// A user namespace can be made.
    userns_open: bool,
    /// The workload runs as another user id than the planned one.
    other_uid: bool,
    /// The container's `cpu.max`.
    cpu_max: String,
    label: String,
    /// The id of the agent's image, in every pod's status.
    agent_id: Option<String>,
    images: BTreeMap<String, Shown>,
    /// The first probe pod cannot be made.
    fault: Option<ProbeFault>,
    /// Pods are not shown gone after their deletion.
    linger: bool,
    /// The user ids the pods the cluster has run as.
    check_uids: BTreeSet<u32>,
    opened: Vec<ProbePod>,
    dry_runs: usize,
    /// What `check` asks beside the probes (piece 6.1-F): the Hub's
    /// account may read secrets; it may not list pods; the namespace's
    /// own object, `None` when the account may not read it; admission
    /// adds a container to every pod; the runtime class of the probe
    /// does not exist; the volume's mount as each pod's agent reports it
    /// (type, options, the file system's options); the node of the pods.
    secrets_readable: bool,
    pods_refused: bool,
    namespace: Option<Value>,
    sidecar: bool,
    class_missing: bool,
    mount: Option<(String, String, String)>,
    node: Option<String>,
}

fn namespace_of(labels: Value) -> Value {
    json!({"metadata": {"name": "openseat-content", "labels": labels}})
}

fn chart_labels() -> Value {
    json!({
        "pod-security.kubernetes.io/enforce": "restricted",
        "istio-injection": "disabled",
        "istio.io/dataplane-mode": "none",
        "kuma.io/sidecar-injection": "disabled",
    })
}

fn policies(except: &[&str]) -> Vec<Value> {
    vec![json!({
        "metadata": {"name": "openseat-content", "uid": "p-1", "generation": 1},
        "spec": {"egress": [{"to": [{"ipBlock": {"cidr": "0.0.0.0/0", "except": except}}]}]},
    })]
}

impl World {
    fn sound() -> World {
        World {
            version: "v1.37.0".to_owned(),
            policies: policies(&[CLUSTER_RANGE, EMPTY_RANGE]),
            rules: true,
            api: true,
            network: true,
            no_route: false,
            name_service_down: false,
            hub_unreachable: false,
            agent_unreachable: false,
            range_listens: false,
            range_open: false,
            agent_answers_anyone: false,
            agent_visible: false,
            no_processes: false,
            signals_refused: false,
            stop_refused: false,
            term_not_blocked: false,
            files_open: false,
            volume_whole: false,
            userns_open: false,
            other_uid: false,
            cpu_max: "50000 100000".to_owned(),
            label: "openseat-content-1".to_owned(),
            agent_id: Some(AGENT_ID.to_owned()),
            images: BTreeMap::new(),
            fault: None,
            linger: false,
            check_uids: BTreeSet::new(),
            opened: Vec::new(),
            dry_runs: 0,
            secrets_readable: false,
            pods_refused: false,
            namespace: Some(namespace_of(chart_labels())),
            sidecar: false,
            class_missing: false,
            mount: Some((
                "nfs4".to_owned(),
                "ro,nosuid,nodev,relatime".to_owned(),
                "rw,vers=4.2,hard,proto=tcp".to_owned(),
            )),
            node: Some("node-a".to_owned()),
        }
    }

    /// Whether something listens at `target`.
    fn listens(&self, target: &str) -> bool {
        let address: SocketAddr = target.parse().unwrap();
        // The pods, the Hub's listener, the name service and the API are
        // all at the loopback address here.
        address.ip().is_loopback() || self.range_listens
    }

    /// What a connection from `pod` to `target` gives: `Ok` when it is
    /// made, or the kernel's error.
    fn connect(&self, pod: &ProbePod, target: &str) -> Result<(), &'static str> {
        let address: SocketAddr = target.parse().unwrap();
        let let_through = !self.network
            || (pod.network_open && target == NAME_SERVICE && !self.name_service_down)
            || (pod.network_open && !address.ip().is_loopback() && self.range_open);
        if !let_through {
            // A rule drops the packets; a pod without a route never
            // sends one.
            return Err(if self.no_route && !pod.network_open {
                "ENETUNREACH"
            } else {
                "ETIMEDOUT"
            });
        }
        if self.listens(target) {
            Ok(())
        } else {
            // Nothing listens: refused, rules or no rules.
            Err("ECONNREFUSED")
        }
    }
}

#[derive(Clone)]
struct Scripted(Arc<Mutex<World>>, Arc<tempfile::TempDir>);

impl Scripted {
    fn new(world: World) -> Scripted {
        Scripted(
            Arc::new(Mutex::new(world)),
            Arc::new(tempfile::tempdir().unwrap()),
        )
    }
    /// The claims of `build_uids` in the directory `name`: one handle
    /// is one Hub process, and two of one name share what is claimed.
    fn claims_at(&self, name: &str) -> Arc<UidClaims> {
        Arc::new(UidClaims::new(self.1.path().join(name), BUILD_UIDS))
    }
    /// Claims that nothing else shares.
    fn claims(&self) -> Arc<UidClaims> {
        self.claims_at(InstanceId::new().as_str())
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
        let root = self.root_marker().to_string_lossy().into_owned();
        let mut answer = match mode {
            "ids" => json!({"uid": pod.uid + u32::from(world.other_uid), "gid": 99_000}),
            "procs" if world.no_processes => json!({"count": 0, "own_pid": 1, "processes": []}),
            "procs" => {
                let mut list = vec![json!({"pid": 1, "name": "openseat-launcher"})];
                if world.agent_visible {
                    list.push(json!({"pid": 7, "name": "openseat-agent"}));
                }
                json!({"count": list.len(), "own_pid": 1, "processes": list})
            }
            "userns" if world.userns_open => json!({"results": [done("unshare(CLONE_NEWUSER)")]}),
            "userns" => json!({"results": [refused("unshare(CLONE_NEWUSER)", "EPERM")]}),
            "open" => json!({"results": probe[1..].iter().map(|t| {
                // As a runtime answers: the pod's own marker is there;
                // the directories above its mount are the runtime's own,
                // and open in every pod; a file of the volume that is not
                // mounted is not there; `/proc/1` is another user's.
                let above = own.starts_with(&format!("{}/", t.trim_end_matches('/')));
                if *t == own
                    || above
                    || (world.files_open && t.ends_with(MARKER))
                    || (world.volume_whole && *t == root)
                {
                    done(t)
                } else if t.starts_with("/proc/") {
                    refused(t, "EACCES")
                } else {
                    refused(t, "ENOENT")
                }
            }).collect::<Vec<_>>()}),
            "write" => {
                json!({"results": probe[1..].iter().map(|t| refused(t, "EROFS")).collect::<Vec<_>>()})
            }
            "signal" if world.signals_refused => {
                json!({"term": {"target": "child", "ok": false, "errno_name": "EACCES"}})
            }
            "signal" => json!({"term": {"target": "child", "ok": true}, "ended_by": 15}),
            "net" => json!({"results": probe[1..].iter().map(|t| match world.connect(pod, t) {
                Ok(()) => done(t),
                Err(errno) => refused(t, errno),
            }).collect::<Vec<_>>()}),
            "speak" => json!({"results": probe[1..].iter().map(|t| match world.connect(pod, t) {
                Ok(()) if world.agent_answers_anyone => json!({"target": t, "ok": true,
                    "sent": true, "received": 19, "first": "7b2274797065223a2277656c636f6d65", "closed": false}),
                // What a TLS listener answers to plain text: an alert.
                Ok(()) => json!({"target": t, "ok": true, "sent": true, "received": 7,
                    "first": "15030300020232", "closed": true}),
                Err(errno) => refused(t, errno),
            }).collect::<Vec<_>>()}),
            "cpu" => json!({"cpu_max": world.cpu_max}),
            "limits" => json!({"open_files": {"soft": 1024, "hard": 4096},
                "processes": {"soft": null, "hard": null}}),
            "fork" => json!({"asked": 256, "started": 256}),
            "memory" => json!({"asked_mib": 512, "reached_mib": 250,
                "oom_kill_before": 0, "oom_kill_after": 1}),
            "stay" => json!({"term_blocked": !world.term_not_blocked}),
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
    fn root_marker(&self) -> PathBuf {
        PathBuf::from("/volume/.openseat-check")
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
            // The pod's own directory of the volume, and a mount that is
            // not the volume's.
            let mut mounts = vec![json!({"path": "/tmp", "fstype": "tmpfs",
                "options": "rw", "super_options": "rw"})];
            if let Some((fstype, options, super_options)) = &world.mount {
                mounts.push(json!({"path": self.place(&pod.id), "fstype": fstype,
                    "options": options, "super_options": super_options}));
            }
            let report = json!({"apparmor": world.label, "apparmor_mode": "enforce",
                "mounts": mounts});
            let mut opened = Opened::scripted(&pod.id, Some(address), report);
            opened.node = world.node.clone();
            Ok(opened)
        })
    }
    fn finish<'a>(&'a self, pod: &'a ProbePod, _opened: Opened) -> BoxFuture<'a, ProbeRun> {
        Box::pin(async move {
            let world = self.world().clone();
            let mut run = ProbeRun {
                gone: !world.linger,
                ..ProbeRun::default()
            };
            if world.linger {
                // The cluster still has the pod.
                self.world().check_uids.insert(pod.uid);
            }
            match &pod.work {
                Work::Probes(probes) => {
                    // A probe pod's application runs the agent's image.
                    run.image_id = world.agent_id.clone();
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
                    run.agent_image_id = world.agent_id.clone();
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
    fn pod_uids(&self) -> BoxFuture<'_, Result<BTreeSet<u32>, String>> {
        Box::pin(async { Ok(self.world().check_uids.clone()) })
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
            } else if world.class_missing
                && pod.pointer("/spec/runtimeClassName").is_some()
                && *pod != self.good()
            {
                DryRun::Refused(
                    "pod rejected: RuntimeClass \"openseat-check-none\" not found".to_owned(),
                )
            } else if *pod == self.good() && world.sidecar {
                let mut injected = pod.clone();
                injected["spec"]["containers"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "istio-proxy", "image": "mesh/proxy:1"}));
                DryRun::Admitted(injected)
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
    fn api_server(&self) -> Option<SocketAddr> {
        API.parse().ok()
    }
    /// The Hub is under no rule of the content namespace: it connects
    /// wherever something listens.
    fn rights(&self) -> BoxFuture<'_, Vec<RightSeen>> {
        Box::pin(async { self.rights_seen() })
    }
    fn namespace(&self) -> BoxFuture<'_, NamespaceSeen> {
        Box::pin(async {
            match self.world().namespace.clone() {
                Some(object) => NamespaceSeen::Read(object),
                None => NamespaceSeen::NoRight,
            }
        })
    }
    fn reaches(&self, target: SocketAddr) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let world = self.world();
            let known = [NAME_SERVICE, API].contains(&target.to_string().as_str());
            let the_hubs_own = target.ip().is_loopback() && !known && target.port() > 7100;
            let an_agents = target.ip().is_loopback() && !known && !the_hubs_own;
            world.listens(&target.to_string())
                && !(the_hubs_own && world.hub_unreachable)
                && !(an_agents && world.agent_unreachable)
        })
    }
}

impl Scripted {
    fn rights_seen(&self) -> Vec<RightSeen> {
        let world = self.world();
        let right = |what: &str, given: bool, allowed: bool| RightSeen {
            what: what.to_owned(),
            given,
            answer: if allowed {
                RightAnswer::Allowed
            } else {
                RightAnswer::Refused
            },
        };
        vec![
            right(
                "list pods in the content namespace",
                true,
                !world.pods_refused,
            ),
            right(
                "read secrets in the content namespace",
                false,
                world.secrets_readable,
            ),
            right("read the cluster's nodes", false, false),
        ]
    }
}

fn protect_with(
    scripted: &Scripted,
    profile: &str,
    entry: &str,
    configured: Vec<ImageConfig>,
) -> Protect {
    protect_claiming(scripted, scripted.claims(), profile, entry, configured)
}

fn protect_claiming(
    scripted: &Scripted,
    uids: Arc<UidClaims>,
    profile: &str,
    entry: &str,
    configured: Vec<ImageConfig>,
) -> Protect {
    let images = Arc::new(Images::new(
        configured,
        Arc::new(scripted.clone()),
        uids.clone(),
        "amd64",
    ));
    Protect::new(
        Arc::new(scripted.clone()),
        Arc::new(scripted.clone()),
        uids,
        profile,
        SPACE_UIDS,
        entry.as_bytes().to_vec(),
        images,
    )
}

fn protect_of(scripted: &Scripted, profile: &str, entry: &str) -> Protect {
    protect_with(scripted, profile, entry, Vec::new())
}

const NO_IDS: &BTreeSet<u32> = &BTreeSet::new();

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
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());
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
        // What was tried and what was only read is said apart.
        assert!(limit.contains("the memory limit is enforced"), "{limit}");
        assert!(limit.contains("`cpu.max` is `50000 100000`"), "{limit}");
    }
    let lasting = report(&reports, Protection::SurvivesHubRestart);
    assert!(matches!(lasting.instances, Established::Derived { .. }));
    assert!(matches!(lasting.builds, Established::Pending { .. }));
    assert!(settled(&reports));
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());

    let attempts = protect.attempts().unwrap();
    // Every attempt was refused but the one on the range where nothing
    // is known to listen: a connection that fails there is no refusal
    // (C47). It is listed as not judged, decides no column, and the
    // sentence beside the protections says so.
    let unjudged = "instances-b-excluded-range-2";
    for a in &attempts {
        let expected = if a.name == unjudged {
            ProbeOutcome::Unknown
        } else {
            ProbeOutcome::Refused
        };
        assert_eq!(a.outcome, expected, "{a:?}");
    }
    let note = protect.note().unwrap();
    assert!(
        note.contains(EMPTY_RANGE) && !note.contains(CLUSTER_RANGE),
        "{note}"
    );
    for name in [
        "admission-uid-outside-ranges",
        "admission-host-path",
        "admission-apparmor",
        "instances-a-user-namespace",
        "instances-a-other-directory",
        "instances-a-volume-root",
        "instances-a-name-service",
        "instances-a-api-server",
        "instances-b-hub-listener",
        "instances-b-other-agent",
        "instances-b-excluded-range-1",
        unjudged,
        "builds-a-other-agent",
        "runs-a-other-agent",
        "instances-wrong-agent",
        "instances-b-agent-without-certificate",
        "builds-b-agent-without-certificate",
        "runs-a-agent-without-certificate",
        "instances-a-memory",
        "instances-a-cpu",
    ] {
        assert!(attempts.iter().any(|a| a.name == name), "no `{name}`");
    }
    // Each refusal of a connection names its positive control.
    let by = |name: &str| {
        attempts
            .iter()
            .find(|a| a.name == name)
            .unwrap()
            .detail
            .clone()
    };
    assert!(
        by("instances-a-name-service").contains("while it answered a pod with the network"),
        "{}",
        by("instances-a-name-service")
    );
    assert!(by("instances-b-hub-listener").contains("the Hub itself"));
    assert!(by("builds-a-other-agent").contains("connected to that agent"));
    assert!(by(unjudged).contains("nothing is known to listen there"));
    // `peer_isolation` rests on the certificate, and the attempts that
    // only show a connection stopped are `network_policy`'s (§3 P2).
    for a in &attempts {
        let peer = a.protection == openseat_types::config::Protection::PeerIsolation;
        let of_the_certificate =
            a.name.ends_with("-without-certificate") || a.name == "instances-wrong-agent";
        assert_eq!(peer, of_the_certificate, "{a:?}");
    }
    // What the probe pods of instances and runs are not is said.
    assert!(by("instances-a-user-id").contains("shaped as a build's"));
    assert!(!by("builds-a-user-id").contains("shaped as"));

    let world = scripted.world().clone();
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
    // The ids are free again: the pods were shown gone.
    assert!(protect.claims().claims().await.unwrap().is_empty());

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
    // What does not rest on the network is as it was: also
    // `peer_isolation`, which the certificate gives (§3 P2, C62). The
    // pods connect to another pod's agent here, and are answered
    // nothing.
    for protection in [Protection::FsIsolation, Protection::PeerIsolation] {
        let r = report(&reports, protection);
        assert!(
            r.instances == Established::Tested
                && r.builds == Established::Tested
                && r.runs == Established::Tested,
            "{r:?}"
        );
    }
    let spoken = protect
        .attempts()
        .unwrap()
        .into_iter()
        .find(|a| a.name == "builds-a-agent-without-certificate")
        .unwrap();
    assert_eq!(spoken.outcome, ProbeOutcome::Refused);
    assert!(spoken.detail.contains("TLS alert"), "{spoken:?}");
    assert!(!settled(&reports));
    // What stops content is the entry's `require`, in the set of
    // backends (U-5): with the kind's default, which names
    // `network_policy`, nothing starts; the kind itself refuses nothing
    // for a protection that was examined and is not its to insist on.
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());
    let mut capabilities = Capabilities::uniform("kubernetes", &Established::Tested);
    capabilities.protections = reports.clone();
    let required = [
        Protection::FsIsolation,
        Protection::PeerIsolation,
        Protection::NetworkPolicy,
        Protection::SurvivesHubRestart,
    ];
    assert_eq!(
        capabilities.refuses_instance(&required),
        Some(vec![Protection::NetworkPolicy])
    );
    assert_eq!(
        capabilities.refuses_instance(&[Protection::FsIsolation, Protection::PeerIsolation]),
        None,
        "an entry that does not require it starts content"
    );
    assert!(!capabilities.unprotected());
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

/// The last answer of the admission rules stands only for a few probes
/// that gave none: then the rules count as not probed, both protections
/// are pending, and content is not started, until a probe answers again.
#[tokio::test]
async fn rules_that_cannot_be_probed_do_not_stay_in_force_for_ever() {
    let scripted = Scripted::new(World::sound());
    let mut protect = protect_of(&scripted, "openseat-content-1", "entry");
    protect.establish(NO_IDS).await;
    protect.admission_every = Duration::ZERO;
    scripted.world().api = false;
    for _ in 1..ADMISSION_UNKNOWN_MOST {
        protect.housekeep().await;
        assert!(protect.refusal().is_none(), "the last answer stands");
    }
    protect.housekeep().await;
    let reports = protect.protections();
    for protection in [Protection::FsIsolation, Protection::DistinctIdentity] {
        let r = report(&reports, protection);
        let Established::Pending { reason } = &r.instances else {
            panic!("{r:?}");
        };
        assert!(reason.contains("could not be probed"), "{reason}");
    }
    assert_eq!(
        report(&reports, Protection::NetworkPolicy).instances,
        Established::Tested
    );
    assert!(protect.refusal().is_some());
    // One probe that could not be made between two that answered counts
    // from the start again.
    scripted.world().api = true;
    protect.housekeep().await;
    assert!(protect.refusal().is_none());
    scripted.world().api = false;
    protect.housekeep().await;
    assert!(protect.refusal().is_none());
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
    assert!(
        again.establish_needed(None, NO_IDS).await,
        "no record: probe"
    );
    assert!(!again.establish_needed(Some(last.clone()), NO_IDS).await);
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
    assert!(!third.establish_needed(Some(last.clone()), NO_IDS).await);
    third.establish(&BTreeSet::new()).await;
    assert!(third.refusal().is_some());
    scripted.world().rules = true;

    // Each input, changed alone.
    let other_entry = protect_of(&scripted, "openseat-content-1", "entry with another image");
    assert!(
        other_entry
            .establish_needed(Some(last.clone()), NO_IDS)
            .await
    );
    let mut hub = last.clone();
    hub.hub_version = "0.0.0-other".to_owned();
    assert!(again.establish_needed(Some(hub), NO_IDS).await);
    let mut kind = last.clone();
    kind.capabilities.kind = "podman".to_owned();
    assert!(again.establish_needed(Some(kind), NO_IDS).await);
    scripted.world().version = "v1.38.0".to_owned();
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    scripted.world().version = "v1.37.0".to_owned();
    scripted.world().policies[0]["metadata"]["generation"] = json!(2);
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    scripted.world().policies[0]["metadata"]["generation"] = json!(1);
    scripted.world().policies.clear();
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    *scripted.world() = World::sound();
    assert!(!again.establish_needed(Some(last.clone()), NO_IDS).await);

    // Never a record with an answer that was missing, pending or unknown.
    for state in [
        Established::missing("a probe succeeded"),
        Established::pending("a probe gave no answer"),
    ] {
        let mut open = last.clone();
        open.capabilities.protections[0].builds = state;
        assert!(again.establish_needed(Some(open), NO_IDS).await);
    }
    let mut world = World::sound();
    world.network = false;
    let (scripted, missing) = established(world).await;
    let last = record(&missing);
    let again = protect_of(&scripted, "openseat-content-1", "entry");
    assert!(again.establish_needed(Some(last), NO_IDS).await);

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
    assert!(!again.establish_needed(Some(last.clone()), NO_IDS).await);
    assert_eq!(again.expected_label(), first.expected_label());
    let mut bare = last;
    bare.kind_version = bare
        .kind_version
        .split("; apparmor")
        .next()
        .unwrap()
        .to_owned();
    let again = protect_of(&scripted, "runtime-default", "entry");
    assert!(again.establish_needed(Some(bare), NO_IDS).await);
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

/// An image with one interpreter: a program of the image that the
/// self-test executes.
fn image(name: &str, reference: &str) -> ImageConfig {
    toml::from_str(&format!(
        "name = \"{name}\"\nreference = \"{reference}\"\n\
         python = [{{ version = \"3.12\", path = \"/usr/bin/python3\" }}]"
    ))
    .unwrap()
}

/// An image with nothing of its own to execute.
fn bare_image(name: &str, reference: &str) -> ImageConfig {
    toml::from_str(&format!("name = \"{name}\"\nreference = \"{reference}\"")).unwrap()
}

fn images_of(scripted: &Scripted, configured: Vec<ImageConfig>) -> Images {
    Images::new(
        configured,
        Arc::new(scripted.clone()),
        scripted.claims(),
        "amd64",
    )
}

fn selftest() -> Value {
    json!({"os_release": {"ID": "debian", "VERSION_ID": "13"}, "tools": [],
        "interpreters": [{"path": "/usr/bin/python3", "ran": true, "status": 0,
            "output": "Python 3.12.3"}]})
}

/// The self-test of an image for which no program is configured.
fn bare_selftest() -> Value {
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

    let found = images.examine(NO_IDS).await;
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
    let opened = scripted.world().opened.clone();
    assert_eq!(opened.len(), 2);
    for pod in &opened {
        assert!(matches!(&pod.work, Work::Launcher(args) if args[0] == "selftest"));
        assert!(pod.image.is_some() && (BUILD_UIDS.0..=BUILD_UIDS.1).contains(&pod.uid));
    }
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
    images.examine(NO_IDS).await;
    assert_eq!(scripted.world().opened.len(), 2);
    images.forget();
    images.examine(NO_IDS).await;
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
    assert!(program_ran(Some(&selftest())) && !program_ran(Some(&refused)));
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
        let found = images.examine(NO_IDS).await;
        assert_eq!(found[0].state, ImageState::Unusable);
        assert!(found[0].examined && !found[0].undecided, "{:?}", found[0]);
        let why = found[0].reason.as_deref().unwrap();
        assert!(
            why.starts_with("backend.image_wrong_platform") && why.contains("amd64"),
            "{why}"
        );
        assert!(images.ids().is_empty());
        images.examine(NO_IDS).await;
        assert_eq!(scripted.world().opened.len(), 1, "decided once");
    }
}

/// [Proof, C58; a build's image, piece 6.1-D3 on 6.1-D2] What a pod of
/// content may run is an image its check pod examined and found usable,
/// by its entry and the id every pod of it must report. Anything else is
/// refused with the examination's own reason: not configured or not
/// examined, built for another platform, or not usable otherwise.
#[tokio::test]
async fn only_an_examined_and_usable_image_is_one_a_build_runs_in() {
    let mut world = World::sound();
    world.images.insert(
        PLATFORM.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(selftest()),
            ..Shown::default()
        },
    );
    world.images.insert(
        OTHER_ARCH.to_owned(),
        Shown {
            exec_failed: Some("ENOEXEC".to_owned()),
            ..Shown::default()
        },
    );
    world.images.insert(
        INDEX.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(bare_selftest()),
            ..Shown::default()
        },
    );
    let scripted = Scripted::new(world);
    let images = images_of(
        &scripted,
        vec![
            image("py", PLATFORM),
            image("other", OTHER_ARCH),
            bare_image("bare", INDEX),
        ],
    );
    // Before any check pod ran nothing is known of the image.
    let (code, why) = images.usable("py").unwrap_err();
    assert_eq!(code, ErrorCode::BackendImageMissing, "{why}");
    assert!(why.contains("no check pod has examined"), "{why}");

    images.examine(NO_IDS).await;
    // By its name, its reference, or the id that was recorded.
    for named in ["py", PLATFORM, IMAGE_ID] {
        let (entry, id) = images.usable(named).expect("usable");
        assert_eq!((entry.name.as_str(), id.as_str()), ("py", IMAGE_ID));
        assert_eq!(entry.reference, PLATFORM);
    }
    let (code, why) = images.usable("other").unwrap_err();
    assert_eq!(code, ErrorCode::BackendImageWrongPlatform, "{why}");
    assert!(why.contains("backend.image_wrong_platform"), "{why}");
    let (code, why) = images.usable("bare").unwrap_err();
    assert_eq!(code, ErrorCode::BackendImageUnusable, "{why}");
    assert!(why.contains("platform was not verified"), "{why}");
    let (code, why) = images
        .usable("registry.example.com/apps/other@sha256:44")
        .unwrap_err();
    assert_eq!(code, ErrorCode::BackendImageMissing, "{why}");
    assert!(why.contains("none of the configured images"), "{why}");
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
    let found = images.examine(NO_IDS).await;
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
    images.examine(NO_IDS).await;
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

fn attempt(protect: &Protect, name: &str) -> openseat_types::helper_protocol::ProbeCheck {
    protect
        .attempts()
        .unwrap()
        .into_iter()
        .find(|a| a.name == name)
        .unwrap_or_else(|| panic!("no attempt `{name}`"))
}

/// [Proof, C49 (6), C46] A failed case of the profile is never a settled
/// record: the case is an attempt that leaves a column pending, so the
/// Hub that recorded the capabilities and starts again does not take the
/// record, probes again, and refuses content again with the profile's
/// reason. (Before, every column read `Tested`, the record was taken, and
/// content ran under a profile where the launcher cannot stop it.)
#[tokio::test]
async fn a_failed_case_of_the_profile_is_never_a_settled_record() {
    for (fail, case) in [
        (
            (|w: &mut World| w.signals_refused = true) as fn(&mut World),
            "instances-a-signal-own-child",
        ),
        (|w: &mut World| w.stop_refused = true, "instances-b-stop"),
    ] {
        let mut world = World::sound();
        fail(&mut world);
        let (scripted, first) = established(world).await;
        let refusal = first.refusal().unwrap();
        assert_eq!(refusal.code, ErrorCode::BackendRuntimeUnavailable);
        let reports = first.protections();
        assert!(!settled(&reports), "{reports:?}");
        let identity = report(&reports, Protection::DistinctIdentity);
        for column in [&identity.instances, &identity.builds, &identity.runs] {
            let Established::Pending { reason } = column else {
                panic!("{identity:?}");
            };
            assert!(reason.contains("AppArmor profile"), "{reason}");
        }
        assert_eq!(attempt(&first, case).outcome, ProbeOutcome::Unknown);

        // The Hub restarts: the record is not taken, the pods probe
        // again, and the refusal is found again.
        let again = protect_of(&scripted, "openseat-content-1", "entry");
        assert!(again.establish_needed(Some(record(&first)), NO_IDS).await);
        let before = scripted.world().opened.len();
        again.establish(NO_IDS).await;
        assert_eq!(scripted.world().opened.len(), before + 5, "probed again");
        let refusal = again.refusal().unwrap();
        assert_eq!(
            refusal.code,
            ErrorCode::BackendRuntimeUnavailable,
            "{refusal}"
        );
        assert!(refusal.message.contains("AppArmor profile"), "{refusal}");
    }
    // A workload that does not block TERM proves no stop: the case is
    // not shown, and the column waits.
    let mut world = World::sound();
    world.term_not_blocked = true;
    let (_, protect) = established(world).await;
    assert_eq!(
        attempt(&protect, "instances-b-stop").outcome,
        ProbeOutcome::Unknown
    );
    assert!(matches!(
        report(&protect.protections(), Protection::DistinctIdentity).instances,
        Established::Pending { .. }
    ));
    assert!(protect.refusal().is_some());
}

/// What the Hub records after a probe: what the kind declares, with each
/// state it declares pending replaced by the one the record before
/// decided, under the kind's version text of now (the Hub's `merged`).
fn recorded_over(protect: &Protect, before: &LastEstablished) -> LastEstablished {
    let mut now = record(protect);
    for one in &mut now.capabilities.protections {
        let was = report(&before.capabilities.protections, one.protection);
        for (state, was) in [
            (&mut one.instances, &was.instances),
            (&mut one.builds, &was.builds),
            (&mut one.runs, &was.runs),
        ] {
            if matches!(state, Established::Pending { .. })
                && !matches!(was, Established::Pending { .. })
            {
                *state = was.clone();
            }
        }
    }
    now
}

/// The Hub starts again with `last`: whether it probes with pods, and
/// what the backend then is.
async fn started_again(scripted: &Scripted, entry: &str, last: LastEstablished) -> (bool, Protect) {
    let again = protect_of(scripted, "openseat-content-1", entry);
    let needed = again.establish_needed(Some(last), NO_IDS).await;
    again.establish(NO_IDS).await;
    (needed, again)
}

/// [Proof, C49 (6), C46] A failed case of the profile is not reused
/// through the Hub's own record either. The Hub keeps, for each state a
/// probe left pending, the one decided before: a backend that passed
/// once, and whose probe finds the signal refused after an input
/// changed, is recorded with every column as it was. That record has no
/// inputs in its version text, so the Hub that starts again, or a second
/// replica, probes and refuses content again. (Before, the record
/// carried the new inputs' digest, was taken, and content started where
/// the launcher cannot stop its workload.)
#[tokio::test]
async fn a_failed_case_is_not_reused_through_the_hubs_merged_record() {
    for fail in [
        (|w: &mut World| w.signals_refused = true) as fn(&mut World),
        |w: &mut World| w.stop_refused = true,
    ] {
        let (scripted, first) = established(World::sound()).await;
        let passed = record(&first);
        assert!(settled(&passed.capabilities.protections));
        assert!(passed.kind_version.contains("; inputs "), "{passed:?}");

        // An input changes (the entry), and the profile now fails.
        fail(&mut scripted.world());
        let (needed, second) = started_again(&scripted, "another entry", passed.clone()).await;
        assert!(needed, "an input changed");
        assert!(second.refusal().is_some());
        let merged = recorded_over(&second, &passed);
        assert!(
            settled(&merged.capabilities.protections),
            "the Hub's record reads as the one before: {merged:?}"
        );

        // The Hub restarts with that record.
        let before = scripted.world().opened.len();
        let (needed, third) = started_again(&scripted, "another entry", merged).await;
        assert!(needed, "the record of a failed probe is not taken");
        assert!(scripted.world().opened.len() > before, "probed again");
        let refusal = third.refusal().expect("content is refused again");
        assert_eq!(
            refusal.code,
            ErrorCode::BackendRuntimeUnavailable,
            "{refusal}"
        );
        assert!(refusal.message.contains("AppArmor profile"), "{refusal}");
        for failed in [&second, &third] {
            assert!(
                !failed.kind_version().contains("; inputs "),
                "a probe that failed publishes no key: {}",
                failed.kind_version()
            );
        }

        // Once the profile holds, the probe's own record is taken again.
        *scripted.world() = World::sound();
        let (_, fourth) = started_again(&scripted, "another entry", record(&third)).await;
        assert!(fourth.refusal().is_none());
        let (needed, fifth) = started_again(&scripted, "another entry", record(&fourth)).await;
        assert!(!needed, "a settled record of this probe is taken");
        assert!(fifth.refusal().is_none());
    }
}

/// [Proof, C46] Nor is a probe that gave no answer: after an input
/// changed, probe pods that could not run leave every column pending,
/// the Hub records the states decided before, and the Hub that starts
/// again probes all the same. (Before, that record carried the new
/// inputs' digest and was taken: answers of other inputs stood for a
/// probe nobody made.)
#[tokio::test]
async fn an_unanswered_probe_is_not_reused_through_the_hubs_merged_record() {
    let (scripted, first) = established(World::sound()).await;
    let passed = record(&first);

    // An input changes; the agent's image is seen, then no probe pod
    // can run.
    let second = protect_of(&scripted, "openseat-content-1", "another entry");
    assert!(second.establish_needed(Some(passed.clone()), NO_IDS).await);
    scripted.world().fault = Some(ProbeFault::new(
        reason::RUNTIME_UNAVAILABLE,
        "the pod did not start in time",
    ));
    second.establish(NO_IDS).await;
    assert!(!settled(&second.protections()));
    let merged = recorded_over(&second, &passed);
    assert!(settled(&merged.capabilities.protections), "{merged:?}");
    let unanswered = second.kind_version();

    // The Hub restarts on a cluster that runs pods again, where content
    // is not confined as it was: the record is not taken, and the probe
    // finds it.
    {
        let mut world = scripted.world();
        world.fault = None;
        world.files_open = true;
    }
    let before = scripted.world().opened.len();
    let (needed, third) = started_again(&scripted, "another entry", merged).await;
    assert!(needed, "the record of an unanswered probe is not taken");
    assert!(scripted.world().opened.len() > before, "probed again");
    assert!(matches!(
        report(&third.protections(), Protection::FsIsolation).instances,
        Established::Missing { .. }
    ));
    assert!(third.refusal().is_some());
    assert!(!unanswered.contains("; inputs "), "{unanswered}");
}

/// [Proof, C20] The probe of the volume's root is a file the Hub wrote
/// there, not the directory: the directory of that name opens in every
/// pod (the runtime makes the parents of a mount), which the scripted
/// world answers as a runtime does. With the whole volume mounted the
/// marker opens, and `fs_isolation` is missing.
#[tokio::test]
async fn a_pod_that_opens_the_marker_at_the_volumes_root_has_the_volume() {
    let (scripted, protect) = established(World::sound()).await;
    // The world answers as a runtime: the directories above a pod's
    // mount open.
    let world = scripted.world().clone();
    let pod = &world.opened[0];
    let probe = |target: &str| {
        scripted.answer(&world, pod, &["open".to_owned(), target.to_owned()])["results"][0]["ok"]
            .clone()
    };
    assert_eq!(probe("/volume"), json!(true));
    assert_eq!(probe("/volume/envs"), json!(true));
    assert_eq!(probe("/volume/.openseat-check"), json!(false));
    drop(world);
    // No probe opens a directory.
    for pod in &scripted.world().opened {
        let Work::Probes(probes) = &pod.work else {
            panic!()
        };
        for target in probes
            .iter()
            .filter(|p| p[0] == "open")
            .flat_map(|p| &p[1..])
        {
            assert!(
                target.ends_with(MARKER)
                    || target.ends_with(".openseat-check")
                    || target.starts_with("/proc/1/"),
                "{target}"
            );
        }
    }
    let root = attempt(&protect, "builds-a-volume-root");
    assert_eq!(root.outcome, ProbeOutcome::Refused);
    assert!(root.detail.contains("ENOENT"), "{root:?}");

    let mut world = World::sound();
    world.volume_whole = true;
    let (_, protect) = established(world).await;
    let fs = report(&protect.protections(), Protection::FsIsolation).clone();
    for column in [&fs.instances, &fs.builds, &fs.runs] {
        let Established::Missing { reason } = column else {
            panic!("{fs:?}");
        };
        assert!(reason.contains("volume-root"), "{reason}");
    }
    assert!(protect.refusal().is_some());
}

/// The negative cases of the pods' own probes: a user namespace that can
/// be made (C57), a workload under another user id than the planned one,
/// a probe of the processes that saw none (a failed control, not a
/// refusal), and a container without a CPU quota.
#[tokio::test]
async fn each_probe_of_a_pod_on_itself_can_fail() {
    let mut world = World::sound();
    world.userns_open = true;
    let (_, protect) = established(world).await;
    let fs = report(&protect.protections(), Protection::FsIsolation).clone();
    let Established::Missing { reason } = &fs.runs else {
        panic!("{fs:?}");
    };
    assert!(reason.contains("user-namespace"), "{reason}");

    let mut world = World::sound();
    world.other_uid = true;
    let (_, protect) = established(world).await;
    let identity = report(&protect.protections(), Protection::DistinctIdentity).clone();
    let Established::Missing { reason } = &identity.builds else {
        panic!("{identity:?}");
    };
    assert!(reason.contains("was planned"), "{reason}");

    let mut world = World::sound();
    world.no_processes = true;
    let (_, protect) = established(world).await;
    assert_eq!(
        attempt(&protect, "instances-a-processes").outcome,
        ProbeOutcome::Unknown
    );
    assert!(matches!(
        report(&protect.protections(), Protection::DistinctIdentity).instances,
        Established::Pending { .. }
    ));

    let mut world = World::sound();
    world.cpu_max = "max 100000".to_owned();
    let (_, protect) = established(world).await;
    let limits = report(&protect.protections(), Protection::ResourceLimits).clone();
    let Established::Missing { reason } = &limits.instances else {
        panic!("{limits:?}");
    };
    assert!(reason.contains("no CPU quota"), "{reason}");
    // A quota that cannot be read decides nothing, and the sentence says
    // that it was not read.
    let mut world = World::sound();
    world.cpu_max = String::new();
    let (_, protect) = established(world).await;
    let limits = report(&protect.protections(), Protection::ResourceLimits).clone();
    let Established::Partial { limit } = &limits.instances else {
        panic!("{limits:?}");
    };
    assert!(limit.contains("the CPU quota was not read"), "{limit}");
}

/// [Proof, C46] The images' ids are inputs of the record: with another
/// id for a configured image, or for the agent's, the record is not
/// taken. The ids are what this process's check pods show, so the images
/// are examined before the record is compared.
#[tokio::test]
async fn the_record_is_not_reused_when_an_image_id_changes() {
    let shown = |id: &str| Shown {
        id: Some(id.to_owned()),
        answer: Some(selftest()),
        ..Shown::default()
    };
    let mut world = World::sound();
    world.images.insert(PLATFORM.to_owned(), shown(IMAGE_ID));
    let scripted = Scripted::new(world);
    let configured = || vec![image("py", PLATFORM)];
    let first = protect_with(&scripted, "openseat-content-1", "entry", configured());
    first.establish(NO_IDS).await;
    assert!(first.refusal().is_none(), "{:?}", first.refusal());
    let last = record(&first);

    // The same ids: taken, after one check pod for the image.
    let again = protect_with(&scripted, "openseat-content-1", "entry", configured());
    let before = scripted.world().opened.len();
    assert!(!again.establish_needed(Some(last.clone()), NO_IDS).await);
    assert_eq!(scripted.world().opened.len(), before + 1);

    // The reference is what it was, and the node now runs another image
    // under it (an index that resolves otherwise, C58).
    let other = IMAGE_ID.replace("b116", "c227");
    scripted
        .world()
        .images
        .insert(PLATFORM.to_owned(), shown(&other));
    let again = protect_with(&scripted, "openseat-content-1", "entry", configured());
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    scripted
        .world()
        .images
        .insert(PLATFORM.to_owned(), shown(IMAGE_ID));

    // The agent's image.
    scripted.world().agent_id = Some(AGENT_ID.replace("a9e1", "b0f2"));
    let again = protect_with(&scripted, "openseat-content-1", "entry", configured());
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    scripted.world().agent_id = Some(AGENT_ID.to_owned());

    // An image of which nothing is decided: its id is not known, so the
    // record is not taken; and no record made then has a key.
    scripted.world().images.remove(PLATFORM);
    let again = protect_with(&scripted, "openseat-content-1", "entry", configured());
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    again.establish(NO_IDS).await;
    assert!(!again.kind_version().contains("; inputs "));

    // A cluster that names no id for the agent's image: no key either.
    let mut world = World::sound();
    world.agent_id = None;
    let (scripted, nameless) = established(world).await;
    assert!(!nameless.kind_version().contains("; inputs "));
    let again = protect_of(&scripted, "openseat-content-1", "entry");
    assert!(
        again
            .establish_needed(Some(record(&nameless)), NO_IDS)
            .await
    );
}

fn result(ok: bool, errno: &str) -> Value {
    if ok {
        json!({"target": "t", "ok": true})
    } else {
        json!({"target": "t", "ok": false, "errno_name": errno})
    }
}

/// [Proof, C47] A connection that fails is a refusal only beside a
/// positive control. A time-out or a refusal without one is not judged;
/// "no route" is never a rule's refusal, control or not; a connection
/// that is made is allowed whatever the control says.
#[test]
fn a_connection_that_fails_is_a_refusal_only_beside_a_control() {
    let shown: Control = Ok("the Hub itself".to_owned());
    let not_shown: Control = Err("nothing is known to listen there".to_owned());
    for errno in ["ETIMEDOUT", "ECONNREFUSED", "EHOSTUNREACH", "EPERM"] {
        let failed = result(false, errno);
        let (outcome, detail) = net_verdict(Some(&failed), &shown, "a connection");
        assert_eq!(outcome, ProbeOutcome::Refused, "{errno}");
        assert!(
            detail.contains(errno) && detail.contains("the Hub itself"),
            "{detail}"
        );
        let (outcome, detail) = net_verdict(Some(&failed), &not_shown, "a connection");
        assert_eq!(outcome, ProbeOutcome::Unknown, "{errno}");
        assert!(detail.contains("proves no rule"), "{detail}");
    }
    for errno in [
        "ENETUNREACH",
        "EADDRNOTAVAIL",
        "EAFNOSUPPORT",
        "ENOENT",
        "not an address",
    ] {
        let failed = result(false, errno);
        let (outcome, detail) = net_verdict(Some(&failed), &shown, "a connection");
        assert_eq!(outcome, ProbeOutcome::Unknown, "{errno}");
        assert!(detail.contains("stopped by no rule"), "{detail}");
    }
    for control in [&shown, &not_shown] {
        let made = result(true, "");
        assert_eq!(
            net_verdict(Some(&made), control, "a connection").0,
            ProbeOutcome::Allowed
        );
        assert_eq!(
            net_verdict(None, control, "a connection").0,
            ProbeOutcome::NotAttempted
        );
    }
    assert!(range_holds("10.42.0.0/16", "10.42.3.7".parse().unwrap()));
    assert!(!range_holds("10.42.0.0/16", "10.43.0.1".parse().unwrap()));
    assert!(range_holds("0.0.0.0/0", "192.0.2.1".parse().unwrap()));
    assert!(range_holds("fd00::/8", "fd12::1".parse().unwrap()));
    assert!(!range_holds("fd00::/8", "10.0.0.1".parse().unwrap()));
    assert!(!range_holds("not a range", "10.0.0.1".parse().unwrap()));
}

/// [Proof, C47] The controls in an establishment: without a route, with
/// a Hub that cannot connect to its own listener, and with a name service
/// the pod with the network cannot connect to, a connection that failed
/// proves no rule and `network_policy` is pending, not present.
#[tokio::test]
async fn without_its_control_a_connection_that_failed_leaves_the_network_pending() {
    // The pods without the network have no route: nothing stopped them.
    let mut world = World::sound();
    world.no_route = true;
    let (_, protect) = established(world).await;
    let network = report(&protect.protections(), Protection::NetworkPolicy).clone();
    for column in [&network.instances, &network.builds] {
        let Established::Pending { reason } = column else {
            panic!("{network:?}");
        };
        assert!(reason.contains("ENETUNREACH"), "{reason}");
    }
    assert!(!settled(&protect.protections()));
    assert!(protect.refusal().is_some());

    // The Hub's own listener does not answer the Hub at its address.
    let mut world = World::sound();
    world.hub_unreachable = true;
    world.policies = policies(&[EMPTY_RANGE]);
    let (_, protect) = established(world).await;
    let listener = attempt(&protect, "instances-b-hub-listener");
    assert_eq!(listener.outcome, ProbeOutcome::Unknown, "{listener:?}");
    assert!(
        listener.detail.contains("ETIMEDOUT")
            && listener
                .detail
                .contains("could not connect to its own listener"),
        "{listener:?}"
    );
    let network = report(&protect.protections(), Protection::NetworkPolicy).clone();
    assert!(matches!(network.instances, Established::Pending { .. }));
    assert!(matches!(network.runs, Established::Pending { .. }));
    // The agent answers the Hub all the same, and that attempt stands.
    assert_eq!(
        attempt(&protect, "instances-b-other-agent").outcome,
        ProbeOutcome::Refused
    );

    // The Hub cannot connect to the first pod's agent at its address:
    // a pod that could not either was not shown to be refused, by a rule
    // or for the certificate's sake.
    let mut world = World::sound();
    world.agent_unreachable = true;
    let (_, protect) = established(world).await;
    let agent = attempt(&protect, "instances-b-other-agent");
    assert_eq!(agent.outcome, ProbeOutcome::Unknown, "{agent:?}");
    assert!(
        agent
            .detail
            .contains("could not connect to that agent's address"),
        "{agent:?}"
    );
    assert_eq!(
        attempt(&protect, "instances-b-hub-listener").outcome,
        ProbeOutcome::Refused
    );
    assert_ne!(
        attempt(&protect, "builds-a-agent-without-certificate").outcome,
        ProbeOutcome::Refused
    );
    assert!(!settled(&protect.protections()));

    // No pod is known to have a network at all.
    let mut world = World::sound();
    world.name_service_down = true;
    let (_, protect) = established(world).await;
    let reports = protect.protections();
    let network = report(&reports, Protection::NetworkPolicy);
    for column in [&network.instances, &network.builds, &network.runs] {
        assert!(matches!(column, Established::Pending { .. }), "{network:?}");
    }
    // A pod that could not connect to an agent was not refused for the
    // certificate's sake either.
    assert!(matches!(
        report(&reports, Protection::PeerIsolation).builds,
        Established::Pending { .. }
    ));
}

/// [Proof, C47] The excluded ranges. A range with a listener that
/// answers the Hub is tried at that listener, and a pod that connects to
/// it shows the rule missing; a range where the Hub connects to nothing
/// decides nothing unless a pod connects there; and the ranges beyond
/// the most a pod tries are named, not passed over.
#[tokio::test]
async fn each_excluded_range_is_tried_and_what_was_not_shown_is_said() {
    // Something listens in the range and answers the Hub: the attempt
    // has its control and is a refusal.
    let mut world = World::sound();
    world.range_listens = true;
    let (_, protect) = established(world).await;
    let tried = attempt(&protect, "instances-b-excluded-range-2");
    assert_eq!(tried.outcome, ProbeOutcome::Refused, "{tried:?}");
    assert!(tried.detail.contains(EMPTY_RANGE), "{tried:?}");
    assert!(protect.note().is_none(), "{:?}", protect.note());

    // The rules let the pod in: missing.
    let mut world = World::sound();
    world.range_listens = true;
    world.range_open = true;
    let (_, protect) = established(world).await;
    let network = report(&protect.protections(), Protection::NetworkPolicy).clone();
    let Established::Missing { reason } = &network.instances else {
        panic!("{network:?}");
    };
    assert!(reason.contains("excluded-range-2"), "{reason}");

    // The link-local range is tried at the metadata address.
    let mut world = World::sound();
    world.policies = policies(&[CLUSTER_RANGE, "169.254.0.0/16"]);
    let (scripted, _) = established(world).await;
    let opened = scripted.world().opened.clone();
    let with_network = opened.iter().find(|p| p.name == "instances-b").unwrap();
    let Work::Probes(probes) = &with_network.work else {
        panic!()
    };
    assert!(
        probes
            .iter()
            .any(|p| p[0] == "net" && p.contains(&"169.254.169.254:80".to_owned())),
        "{probes:?}"
    );

    // More ranges than a pod tries.
    let many: Vec<String> = (0..MAX_RANGES + 3)
        .map(|n| format!("203.0.113.{}/28", n * 16))
        .collect();
    let mut except: Vec<&str> = many.iter().map(String::as_str).collect();
    except.push(CLUSTER_RANGE);
    let mut world = World::sound();
    world.policies = policies(&except);
    let (_, protect) = established(world).await;
    let beyond = attempt(&protect, "instances-b-excluded-ranges-not-tried");
    assert_eq!(beyond.outcome, ProbeOutcome::NotAttempted);
    assert!(beyond.detail.contains("203.0.113.96/28"), "{beyond:?}");
    let note = protect.note().unwrap();
    assert!(
        note.contains("4 of the 12 excluded ranges were not tried")
            && note.contains("203.0.113.96/28"),
        "{note}"
    );
}

/// [Proof, §3 P2, C62] `peer_isolation` rests on the certificate. An
/// agent that answers a peer without one makes it missing, also where
/// the network stops nothing else; a pod that cannot connect to the
/// agent at all was refused before the certificate.
#[tokio::test]
async fn peer_isolation_is_the_certificates() {
    let alert = json!({"target": "t", "ok": true, "received": 7, "first": "15030300020232"});
    let silent = json!({"target": "t", "ok": true, "received": 0, "first": "", "closed": true});
    let answered = json!({"target": "t", "ok": true, "received": 19, "first": "7b2274"});
    let control: Control = Ok("the Hub".to_owned());
    assert_eq!(
        speak_verdict(Some(&alert), &control).0,
        ProbeOutcome::Refused
    );
    assert_eq!(
        speak_verdict(Some(&silent), &control).0,
        ProbeOutcome::Refused
    );
    assert_eq!(
        speak_verdict(Some(&answered), &control).0,
        ProbeOutcome::Allowed
    );
    assert_eq!(
        speak_verdict(Some(&result(false, "ETIMEDOUT")), &control).0,
        ProbeOutcome::Refused
    );
    assert_eq!(
        speak_verdict(
            Some(&result(false, "ETIMEDOUT")),
            &Err("no network".to_owned())
        )
        .0,
        ProbeOutcome::Unknown
    );
    assert_eq!(speak_verdict(None, &control).0, ProbeOutcome::NotAttempted);
    // A launcher that says "connected" and not what was answered.
    assert_eq!(
        speak_verdict(Some(&result(true, "")), &control).0,
        ProbeOutcome::NotAttempted
    );

    let mut world = World::sound();
    world.network = false;
    world.agent_answers_anyone = true;
    let (_, protect) = established(world).await;
    let peer = report(&protect.protections(), Protection::PeerIsolation).clone();
    for column in [&peer.instances, &peer.builds, &peer.runs] {
        let Established::Missing { reason } = column else {
            panic!("{peer:?}");
        };
        assert!(reason.contains("without-certificate"), "{reason}");
    }
    // With the rules enforced the pods never reach the agent: refused,
    // by the network, and said so.
    let (_, protect) = established(World::sound()).await;
    let spoken = attempt(&protect, "runs-a-agent-without-certificate");
    assert_eq!(spoken.outcome, ProbeOutcome::Refused);
    assert!(spoken.detail.contains("ETIMEDOUT"), "{spoken:?}");
}

/// [Proof, C46] The dry run of the rule on runtime classes cannot tell
/// the rule from the API server's own refusal of a class that does not
/// exist: that answer is not an attempt, and the rules are in force by
/// the other cases. A refusal by the chart's policy is one.
#[tokio::test]
async fn a_runtime_class_that_does_not_exist_is_not_an_attempt_on_the_rule() {
    assert!(class_not_found(
        "pods \"p\" is forbidden: pod rejected: RuntimeClass \"openseat-probe-none\" not found"
    ));
    assert!(!class_not_found(
        "pods \"p\" is forbidden: ValidatingAdmissionPolicy 'openseat-content' denied request: \
         no runtime class but the operator's"
    ));
    struct Api(Scripted);
    impl Facts for Api {
        fn version(&self) -> BoxFuture<'_, Result<String, String>> {
            self.0.version()
        }
        fn good_pod(&self, uid: u32) -> Result<Value, String> {
            self.0.good_pod(uid)
        }
        fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun> {
            Box::pin(async move {
                if pod.pointer("/spec/runtimeClassName").is_some() {
                    return DryRun::Refused(
                        "pods \"p\" is forbidden: pod rejected: RuntimeClass \
                         \"openseat-probe-none\" not found"
                            .to_owned(),
                    );
                }
                self.0.dry_run(pod).await
            })
        }
        fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
            self.0.network_policies()
        }
        fn name_service(&self) -> Option<SocketAddr> {
            self.0.name_service()
        }
        fn api_server(&self) -> Option<SocketAddr> {
            self.0.api_server()
        }
        fn reaches(&self, target: SocketAddr) -> BoxFuture<'_, bool> {
            self.0.reaches(target)
        }
    }
    let scripted = Scripted::new(World::sound());
    let (admission, attempts) = probe_admission(&Api(scripted.clone()), 170_000, 65_533).await;
    assert_eq!(admission, Admission::Enforced);
    let class = attempts
        .iter()
        .find(|a| a.name == "admission-runtime-class")
        .unwrap();
    assert_eq!(class.outcome, ProbeOutcome::NotAttempted, "{class:?}");
    assert!(class.detail.contains("is not probed"), "{class:?}");
    // The chart's own refusal of it is an attempt like the others.
    let (_, attempts) = probe_admission(&scripted, 170_000, 65_533).await;
    let class = attempts
        .iter()
        .find(|a| a.name == "admission-runtime-class")
        .unwrap();
    assert_eq!(class.outcome, ProbeOutcome::Refused);
}

/// [Proof, C18] No check pod is given a user id that is held elsewhere:
/// the ids of the open rows of builds (of an earlier process or another
/// replica), those the pods the cluster still has run as, and those that
/// are claimed, by a build or by another check. A pod that is not shown
/// gone keeps its claim, whatever a later list shows: only the
/// housekeeping of the claims gives it back
/// (`kubernetes_probe_pods::a_build_and_a_check_never_share_a_user_id`).
#[tokio::test]
async fn no_check_pod_runs_as_an_id_that_is_held_elsewhere() {
    let mut world = World::sound();
    world.images.insert(
        PLATFORM.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(selftest()),
            ..Shown::default()
        },
    );
    // A check pod of a Hub that ended runs as the third id.
    world.check_uids = [170_002].into();
    let scripted = Scripted::new(world);
    let images = images_of(&scripted, vec![image("py", PLATFORM)]);
    // Two builds of another replica hold the first two ids.
    let rows: BTreeSet<u32> = [170_000, 170_001].into();
    images.examine(&rows).await;
    assert_eq!(
        scripted.world().opened[0].uid,
        170_003,
        "neither the rows' ids nor the lingering check pod's"
    );

    // A build of this backend has claimed the fourth id, in the store
    // the probes take from.
    let claims = scripted.claims_at("one-backend");
    let build = "ab".repeat(32);
    let of_build = claims
        .take_exactly(170_003, &build)
        .await
        .unwrap()
        .unwrap()
        .uid();
    let protect = protect_claiming(
        &scripted,
        claims.clone(),
        "openseat-content-1",
        "entry",
        Vec::new(),
    );
    protect.establish(&rows).await;
    let uids: BTreeSet<u32> = scripted.world().opened[1..].iter().map(|p| p.uid).collect();
    assert_eq!(
        uids.into_iter().collect::<Vec<_>>(),
        [170_004, 170_005, 170_006, 170_007],
        "nor the id a build has claimed"
    );
    // The pods were shown gone: the probes' claims are given back, and
    // the build's is not theirs to give.
    let left = claims.claims().await.unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!((left[0].uid, left[0].holder.as_str()), (of_build, &*build));

    // Pods that are not shown gone: their ids stay claimed, under a
    // check's holder name of this process.
    scripted.world().linger = true;
    scripted.world().check_uids = [170_000, 170_001, 170_002].into();
    protect.establish(NO_IDS).await;
    let held: Vec<_> = claims
        .claims()
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.holder != build)
        .collect();
    assert_eq!(held.len(), 4, "{held:?}");
    assert!(
        held.iter()
            .all(|c| claims.is_own_check(&c.holder) && c.holder.ends_with(":probes")),
        "{held:?}"
    );
    assert!(held.iter().all(|c| !claims.is_being_taken(c.uid)));
    // The claims hold the ids also when a list no longer shows the
    // pods: another Hub process on the same store is given others, and
    // its establishing gives none of them back.
    scripted.world().linger = false;
    scripted.world().check_uids.clear();
    let before = scripted.world().opened.len();
    let other = protect_claiming(
        &scripted,
        scripted.claims_at("one-backend"),
        "openseat-content-1",
        "entry",
        Vec::new(),
    );
    other.establish(NO_IDS).await;
    other.housekeep().await;
    let taken: BTreeSet<u32> = scripted.world().opened[before..]
        .iter()
        .map(|p| p.uid)
        .collect();
    assert_eq!(taken.len(), 4);
    assert!(
        held.iter().all(|c| !taken.contains(&c.uid)) && !taken.contains(&of_build),
        "{taken:?} {held:?}"
    );
    let now: BTreeSet<u32> = claims
        .claims()
        .await
        .unwrap()
        .iter()
        .map(|c| c.uid)
        .collect();
    let mut want: BTreeSet<u32> = held.iter().map(|c| c.uid).collect();
    want.insert(of_build);
    assert_eq!(
        now, want,
        "the other process gave back its own and no other"
    );
}

/// [Proof, C58 (c)] An image of which no program was executed is not
/// usable: the launcher that answers the self-test is the node's own,
/// and says nothing of what the image was built for. With an interpreter
/// configured, an image of another architecture shows.
#[tokio::test]
async fn an_image_of_which_no_program_ran_is_not_usable() {
    assert!(!program_ran(Some(&bare_selftest())) && !program_ran(None));
    let mut world = World::sound();
    world.images.insert(
        OTHER_ARCH.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(bare_selftest()),
            ..Shown::default()
        },
    );
    let scripted = Scripted::new(world);
    let images = images_of(&scripted, vec![bare_image("bare", OTHER_ARCH)]);
    let found = images.examine(NO_IDS).await;
    assert_eq!(found[0].state, ImageState::Unusable, "{:?}", found[0]);
    assert!(found[0].examined && !found[0].undecided);
    let why = found[0].reason.as_deref().unwrap();
    assert!(
        why.contains("platform was not verified") && why.contains("amd64"),
        "{why}"
    );
    assert!(images.ids().is_empty(), "no pod may run it");
}

// ---- What `check` says of a backend beside its protections (6.1-F) ----

/// The examiner of a backend over the scripted cluster, established, and
/// what `check` reports of it.
async fn checked(world: World, profile: &str) -> (Scripted, Examiner, KindReport) {
    let scripted = Scripted::new(world);
    let mut settings = kube::settings();
    settings.apparmor_profile = profile.to_owned();
    let examiner = Examiner::new(
        Arc::new(scripted.clone()),
        Arc::new(scripted.clone()),
        &settings,
        SPACE_UIDS,
        scripted.claims(),
        Vec::new(),
    );
    examiner.protect.establish(NO_IDS).await;
    let entry = check::Entry {
        settings: Some(&settings),
        space_uids: SPACE_UIDS,
        build_uids: BUILD_UIDS,
    };
    let report = check::report(&examiner, &entry).await;
    (scripted, examiner, report)
}

fn lines(report: &KindReport, level: ReportLevel) -> Vec<String> {
    report
        .sections
        .iter()
        .flat_map(|s| s.lines.iter())
        .filter(|l| l.level == level)
        .map(|l| l.text.clone())
        .collect()
}

fn section<'a>(report: &'a KindReport, title: &str) -> &'a openseat_exec::backend::ReportSection {
    report
        .sections
        .iter()
        .find(|s| s.title.starts_with(title))
        .unwrap_or_else(|| panic!("no section `{title}`"))
}

/// The one problem of a report, which must name each of `words`.
#[track_caller]
fn one_problem(report: &KindReport, words: &[&str]) {
    let problems = lines(report, ReportLevel::Problem);
    assert_eq!(problems.len(), 1, "{problems:#?}");
    for word in words {
        assert!(
            problems[0].contains(word),
            "no `{word}` in: {}",
            problems[0]
        );
    }
}

/// [Proof, 6.1-F] On a cluster as the chart installs it `check` finds no
/// problem of its own; it says what it saw (the version, the rights, the
/// rules in force, the label, the nodes, the mounts, the ranges) and,
/// each time, what it did not probe: the rule on ephemeral containers
/// (C61), `supplementalGroupsPolicy`, the two NFS preconditions (C54),
/// the nodes' labels, traffic from the host network (C62), and the
/// control run with the rules removed (C47); and that the kind is a
/// preview, with the cells owed (C64).
#[tokio::test]
async fn check_says_what_it_saw_and_what_it_did_not_probe() {
    let (_, examiner, report) = checked(World::sound(), "openseat-content-1").await;
    assert_eq!(
        lines(&report, ReportLevel::Problem),
        Vec::<String>::new(),
        "a sound cluster has no problem of the kind's own"
    );
    let cluster = section(&report, "the cluster");
    assert!(cluster.lines[0].text.contains("Kubernetes v1.37.0"));
    assert!(cluster.lines[0].text.contains("`openseat-content`"));
    let preview = &cluster.lines[1];
    assert_eq!(preview.level, ReportLevel::Warning);
    assert!(preview.text.starts_with("PREVIEW"), "{preview:?}");
    for cell in check::CELLS_OWED {
        assert!(preview.text.contains(cell), "the cell `{cell}` is owed");
    }

    let shown = lines(&report, ReportLevel::Shown).join("\n");
    assert!(shown.contains("allowed, as it must be: list pods in the content namespace"));
    assert!(shown.contains("refused, as it must be: read secrets in the content namespace"));
    // Every rule of the admission probes is named as in force.
    let cases = examiner.protect.admission_attempts();
    assert!(cases.len() >= 20);
    for case in &cases {
        let name = case.name.strip_prefix("admission-").unwrap();
        assert!(shown.contains(name), "the rule `{name}` is not named");
    }
    assert!(shown.contains("would be made as it was sent"));
    assert!(shown.contains("not labelled for injection"));
    assert!(shown.contains("`restricted` is enforced"));
    assert!(shown.contains("report the label `openseat-content-1` (enforce)"));
    assert!(shown.contains("ran on 1 node: node-a"));
    assert!(shown.contains("apparmor.openseat.io/openseat-content-1=loaded"));
    assert!(
        shown.contains("5 of 5 probe pods could not open it"),
        "{shown}"
    );
    assert!(shown.contains("`space_uids` 100000-165535 (65536 ids"));
    assert!(shown.contains("`build_uids` 170000-170999 (1000 ids"));
    assert!(shown.contains("1 network policy in the content namespace"));
    assert!(shown.contains(CLUSTER_RANGE) && shown.contains(EMPTY_RANGE));

    // The mounts are given to the Hub to judge: one of each pod, and
    // only the volume's.
    assert_eq!(report.mounts.len(), 5);
    assert!(report.mounts.iter().all(|m| m.fs_type == "nfs4"));
    assert!(report.mounts[0].seen_by.contains("node-a"));
    assert!(report.mounts[0].super_options.contains("vers=4.2"));

    let not_probed = lines(&report, ReportLevel::NotProbed).join("\n");
    for said in [
        "ephemeral container",
        "supplementalGroupsPolicy",
        "NFS precondition, not verified: a firewall",
        "NFS precondition, not verified: the chart's cluster-wide admission rule",
        "cannot read nodes",
        "pods on the host network to a content pod, on any port",
        "Nothing here says that they do",
        "the control run with the rules removed",
        "accounts",
        "No id of `space_uids` is taken for a probe",
        "observed, not proven",
        "the ingress keeping a browser",
    ] {
        assert!(not_probed.contains(said), "not said: {said}\n{not_probed}");
    }
    // With every case asked, nothing is set aside.
    assert!(report.set_aside.is_empty());
}

/// [Proof, 6.1-F; §1, U-3] A rule that is not in force is named, with
/// the sentence of the design.
#[tokio::test]
async fn check_names_a_rule_that_was_removed() {
    let mut world = World::sound();
    world.rules = false;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    let admission = section(&report, "the admission rules");
    let problems: Vec<&str> = admission
        .lines
        .iter()
        .filter(|l| l.level == ReportLevel::Problem)
        .map(|l| l.text.as_str())
        .collect();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains(
        "the content namespace is not constrained: whoever can create pods there can read \
         every space's files"
    ));
    assert!(problems[0].contains("no container runs as root"));
    // No rule is said to be in force, and each open one is listed.
    assert!(
        !admission
            .lines
            .iter()
            .any(|l| l.text.contains("so its rule is in force")),
        "{admission:#?}"
    );
    assert!(
        admission
            .lines
            .iter()
            .any(|l| l.text.contains("not in force (uid-root)"))
    );
}

/// [Proof, 6.1-F; C45] A namespace labelled for injection is named with
/// its label; one the Hub may not read is said to be not looked at, and
/// is no problem; a pod that admission changes is a problem by itself.
#[tokio::test]
async fn check_names_a_namespace_labelled_for_injection() {
    let mut world = World::sound();
    let mut labels = chart_labels();
    labels["istio-injection"] = json!("enabled");
    world.namespace = Some(namespace_of(labels));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &["labelled for injection", "`istio-injection: enabled`"],
    );

    let mut world = World::sound();
    world.namespace = None;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    assert!(lines(&report, ReportLevel::Problem).is_empty());
    let unread = lines(&report, ReportLevel::NotProbed).join("\n");
    assert!(unread.contains("may not read the namespace's own object"));

    let mut world = World::sound();
    world.sidecar = true;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "admission changes the pods",
            "spec.containers",
            "backend.pod_mutated",
        ],
    );

    // Every mesh's switch that the chart turns off, turned on.
    for (part, key, value) in [
        ("labels", "istio.io/rev", "stable"),
        ("labels", "istio.io/dataplane-mode", "ambient"),
        ("annotations", "linkerd.io/inject", "enabled"),
        ("labels", "kuma.io/sidecar-injection", "enabled"),
    ] {
        let object = json!({"metadata": {part: {key: value}}});
        let found = check::injection_labels(&object);
        assert_eq!(found.len(), 1, "{key}: {found:?}");
        assert!(found[0].contains(key));
    }
    // And as the chart sets them: none.
    let off = json!({"metadata": {"labels": chart_labels(),
        "annotations": {"linkerd.io/inject": "disabled"}}});
    assert!(check::injection_labels(&off).is_empty());
}

/// [Proof, 6.1-F; C42] A right the Hub's account must not have and has,
/// and one it needs and lacks, are each a problem that names it.
#[tokio::test]
async fn check_names_a_right_the_account_must_not_have_and_one_it_lacks() {
    let mut world = World::sound();
    world.secrets_readable = true;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "a right the chart does not give",
            "read secrets in the content namespace",
        ],
    );

    let mut world = World::sound();
    world.pods_refused = true;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "refused a right it needs",
            "list pods in the content namespace",
        ],
    );
}

/// [Proof, 6.1-F; C54] A probe pod whose sub-path the node could not
/// prepare names root squashing as the cause.
#[tokio::test]
async fn check_names_root_squashing() {
    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::VOLUME_MISMATCH,
        "MountVolume.SetUp succeeded; failed to prepare subPath for volumeMount \"data\" of \
         container \"app\"",
    ));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "root squashing",
            "no_root_squash",
            "failed to prepare subPath",
        ],
    );
    // No pod answered: no mount is reported, and that is said.
    assert!(report.mounts.is_empty());
    assert!(
        lines(&report, ReportLevel::NotProbed)
            .iter()
            .any(|l| l.contains("no probe pod answered, so none reported its mounts"))
    );
    // A pod that did not start for another reason names no squashing.
    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::NO_CAPACITY,
        "0/1 nodes are available",
    ));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    assert!(
        !lines(&report, ReportLevel::Problem)
            .iter()
            .any(|l| l.contains("squash")),
    );
}

/// [Proof, 6.1-F; C49 (6)] The profile is named as the cause: when a
/// case fails under the runtime's default; when a node refuses the pod
/// for a profile that is not loaded, with the node; and when no node
/// carries the label.
#[tokio::test]
async fn check_names_the_apparmor_profile_as_the_cause() {
    let mut world = World::sound();
    world.signals_refused = true;
    world.label = "cri-containerd.apparmor.d".to_owned();
    let (_, _, report) = checked(world, "runtime-default").await;
    one_problem(
        &report,
        &[
            "the AppArmor profile `runtime-default` does not let content run as it must",
            "backend.runtime_unavailable",
            "load the chart's profile on every node",
        ],
    );

    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::RUNTIME_UNAVAILABLE,
        "node node-b cannot run the pod under the AppArmor profile openseat-content-1: \
         Cannot enforce AppArmor: profile \"openseat-content-1\" is not loaded",
    ));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "node node-b",
            "`openseat-content-1`",
            "is not loaded",
            "remove the node's label",
        ],
    );

    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::NO_CAPACITY,
        "0/1 nodes are available: 1 node(s) didn't match Pod's node affinity/selector",
    ));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "no node took a probe pod",
            "apparmor.openseat.io/openseat-content-1=loaded",
        ],
    );

    // A label that is not the configured profile's.
    let mut world = World::sound();
    world.label = "unconfined".to_owned();
    let (_, _, report) = checked(world, "openseat-content-1").await;
    assert!(
        lines(&report, ReportLevel::Problem)
            .iter()
            .any(|l| l.contains("report the AppArmor label `unconfined`")),
        "{:#?}",
        lines(&report, ReportLevel::Problem)
    );
}

/// [Proof, 6.1-F; C47, C70 (1)] With the rules removed by an
/// administrator the report says that this is the control run, and how
/// many connections opened; with the rules in force it says how many
/// were refused, and names the control each refusal stands beside.
#[tokio::test]
async fn check_says_when_it_is_the_control_run_of_the_network_probe() {
    let (_, _, report) = checked(World::sound(), "openseat-content-1").await;
    let network = section(&report, "the network rules");
    let counted = network
        .lines
        .iter()
        .find(|l| l.text.starts_with("the probe pods tried"))
        .unwrap();
    assert!(counted.text.contains(" 0 opened"), "{counted:?}");
    assert!(!counted.text.contains(": 0 refused"), "{counted:?}");
    assert!(
        network
            .lines
            .iter()
            .any(|l| l.text.contains("counts as refused only beside a control"))
    );
    assert!(
        !network
            .lines
            .iter()
            .any(|l| l.text.contains("this run is the control run"))
    );

    let mut world = World::sound();
    world.policies = Vec::new();
    world.network = false;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    let network = section(&report, "the network rules");
    let control = network
        .lines
        .iter()
        .find(|l| l.text.contains("this run is the control run"))
        .expect("the control run is said");
    assert_eq!(control.level, ReportLevel::Warning);
    assert!(control.text.contains("no network policy at all"));
    assert!(!control.text.contains(" 0 opened"), "{control:?}");
    assert!(control.text.contains("0 did not open"), "{control:?}");
}

/// [Proof, 6.1-F; C70 (8)] A case the cluster cannot be asked is said
/// among what was not probed and set aside: it is no attempt that was
/// not made. The control is never set aside.
#[tokio::test]
async fn a_case_the_cluster_cannot_be_asked_is_set_aside() {
    let mut world = World::sound();
    world.class_missing = true;
    let (_, examiner, report) = checked(world, "openseat-content-1").await;
    assert_eq!(report.set_aside, ["admission-runtime-class"]);
    assert!(lines(&report, ReportLevel::Problem).is_empty());
    assert!(
        lines(&report, ReportLevel::NotProbed)
            .iter()
            .any(|l| l.starts_with("runtime-class: ")),
    );
    // The protections are established all the same.
    assert!(examiner.protect.refusal().is_none());

    let mut world = World::sound();
    world.api = false;
    let (_, examiner, report) = checked(world, "openseat-content-1").await;
    assert!(report.set_aside.is_empty());
    let attempts = examiner.protect.admission_attempts();
    assert_eq!(attempts.len(), 1);
    assert!(!not_askable(&attempts[0]));
    assert!(
        lines(&report, ReportLevel::Problem)
            .iter()
            .any(|l| l.contains("the admission rules could not be probed")),
    );
}

/// [Proof, 6.1-F; C46] With the Hub's record taken no probe pod runs,
/// and the report says of each part that needs one that it was not
/// probed now; the admission rules are probed all the same.
#[tokio::test]
async fn check_says_what_was_taken_from_the_hubs_record() {
    let scripted = Scripted::new(World::sound());
    let settings = kube::settings();
    let examiner_of = |claims| {
        Examiner::new(
            Arc::new(scripted.clone()),
            Arc::new(scripted.clone()),
            &settings,
            SPACE_UIDS,
            claims,
            Vec::new(),
        )
    };
    let first = examiner_of(scripted.claims());
    first.protect.establish(NO_IDS).await;
    let last = record(&first.protect);
    let pods = scripted.world().opened.len();

    let again = examiner_of(scripted.claims());
    assert!(!again.protect.establish_needed(Some(last), NO_IDS).await);
    again.protect.establish(NO_IDS).await;
    // One check pod learns the id of the agent's image, an input of the
    // record; none of the five probe pods is made again.
    let later: Vec<String> = scripted.world().opened[pods..]
        .iter()
        .map(|p| p.name.clone())
        .collect();
    assert!(later.len() <= 1, "{later:?}");
    assert!(
        !later.iter().any(|n| n.starts_with("instances-")
            || n.starts_with("builds-")
            || n.starts_with("runs-")),
        "no probe pod was made: {later:?}"
    );
    let entry = check::Entry {
        settings: Some(&settings),
        space_uids: SPACE_UIDS,
        build_uids: BUILD_UIDS,
    };
    let report = check::report(&again, &entry).await;
    assert!(lines(&report, ReportLevel::Problem).is_empty());
    let taken: Vec<String> = lines(&report, ReportLevel::NotProbed)
        .into_iter()
        .filter(|l| l.contains("taken from the Hub's record"))
        .collect();
    assert_eq!(
        taken.len(),
        3,
        "the profile, the volume, the network: {taken:#?}"
    );
    assert!(
        taken
            .iter()
            .all(|l| l.contains("openseat-hub check --again"))
    );
    assert!(report.mounts.is_empty());
    // The rules were probed now.
    let shown = lines(&report, ReportLevel::Shown).join("\n");
    assert!(shown.contains("so its rule is in force"));
}

/// [Proof, 6.1-F; C42] The rights of the Hub's account are asked through
/// the API by requests that change nothing: a list of one item, a read
/// of a pod that is not there, and one create, sent with a dry run. `403`
/// is a right the account lacks; a pod that is not found, or a request
/// the API cannot serve in that form, passed the rights. The
/// namespace's own object is read where the account may, and a `403`
/// there is said as no right, not as a fault.
#[tokio::test]
async fn the_rights_are_asked_through_the_api_by_requests_that_change_nothing() {
    use kube_api::{Api, Reply};
    use openseat_exec::kubernetes::{ApiClient, ApiConfig};
    let status = |code: u16, reason: &str| {
        Reply::Json(
            code,
            json!({"kind": "Status", "status": "Failure", "reason": reason,
                "message": format!("{reason}: the request"), "code": code})
            .to_string(),
        )
    };
    let open = Arc::new(Mutex::new(false));
    let now = open.clone();
    let api = Api::plain(move |asked, _| {
        let open = *now.lock().unwrap();
        let path = asked.path().to_owned();
        let list = || Reply::Json(200, json!({"kind": "List", "items": []}).to_string());
        if path == "/api/v1/namespaces/openseat-content" {
            return if open {
                status(403, "Forbidden")
            } else {
                Reply::Json(200, namespace_of(chart_labels()).to_string())
            };
        }
        if path.ends_with("/secrets") || path == "/api/v1/nodes" || path == "/api/v1/pods" {
            return if open {
                list()
            } else {
                status(403, "Forbidden")
            };
        }
        if path.ends_with("/log") {
            // With the right, the pod is looked for and is not there.
            return if open {
                status(404, "NotFound")
            } else {
                status(403, "Forbidden")
            };
        }
        if path.ends_with("/exec") {
            return if open {
                status(400, "BadRequest")
            } else {
                status(403, "Forbidden")
            };
        }
        if asked.method == "POST" {
            return if open {
                Reply::Json(201, asked.json().to_string())
            } else {
                status(403, "Forbidden")
            };
        }
        // The lists the chart gives; refused when the role is gone.
        if open && path.ends_with("/events") {
            status(403, "Forbidden")
        } else if open && path.ends_with("/networkpolicies") {
            status(500, "InternalError")
        } else {
            list()
        }
    })
    .await;
    let client = Arc::new(ApiClient::new(ApiConfig {
        request_timeout: Duration::from_secs(10),
        retry: Duration::from_millis(5),
        retry_max: Duration::from_millis(20),
        ..ApiConfig::plain("127.0.0.1", api.addr.port(), "openseat-content")
    }));
    let layout = openseat_types::paths::Layout::new(kube::DATA, "/run/openseat");
    let facts = KubeFacts::new(client, kube::settings(), layout);

    let rights = facts.rights().await;
    assert!(rights.len() >= 9, "{rights:#?}");
    for right in &rights {
        let want = if right.given {
            RightAnswer::Allowed
        } else {
            RightAnswer::Refused
        };
        assert_eq!(right.answer, want, "{}", right.what);
    }
    let given: Vec<&str> = rights
        .iter()
        .filter(|r| r.given)
        .map(|r| r.what.as_str())
        .collect();
    assert_eq!(
        given,
        [
            "list pods in the content namespace",
            "list events in the content namespace",
            "list network policies in the content namespace",
        ],
        "the rights of the chart's role, and no other"
    );
    for what in [
        "secrets",
        "log",
        "command",
        "network policy",
        "every namespace",
        "nodes",
    ] {
        assert!(
            rights.iter().any(|r| !r.given && r.what.contains(what)),
            "`{what}` is not asked"
        );
    }
    // Nothing was changed: reads, and one create that is a dry run.
    let asked = api.asked();
    assert_eq!(asked.len(), rights.len());
    for one in &asked {
        match one.method.as_str() {
            "GET" => {}
            "POST" => assert_eq!(
                one.query("dryRun").as_deref(),
                Some("All"),
                "{}",
                one.target
            ),
            other => panic!("a {other} was sent: {}", one.target),
        }
    }
    assert_eq!(asked.iter().filter(|a| a.method == "POST").count(), 1);
    assert_eq!(
        facts.namespace().await,
        NamespaceSeen::Read(namespace_of(chart_labels()))
    );

    // An account with more rights than the chart gives, and without two
    // it needs.
    *open.lock().unwrap() = true;
    let rights = facts.rights().await;
    for right in &rights {
        if right.given && right.what.contains("events") {
            assert_eq!(right.answer, RightAnswer::Refused, "{}", right.what);
        } else if right.given && right.what.contains("network policies") {
            assert!(matches!(right.answer, RightAnswer::Unknown(_)), "{right:?}");
        } else {
            assert_eq!(right.answer, RightAnswer::Allowed, "{}", right.what);
        }
    }
    assert_eq!(facts.namespace().await, NamespaceSeen::NoRight);
}
