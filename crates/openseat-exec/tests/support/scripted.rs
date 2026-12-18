//! A cluster as the probes of the `kubernetes` kind see it, scripted
//! ([`World`]), and what answers for it ([`Scripted`]): each probe of a
//! probe pod as the launcher of a pod answers it, the dry runs, the
//! network policies, the rights of the Hub's account and the namespace's
//! own object. The tests of the protections (`kubernetes_protect`) and
//! the Hub's tests of `check` on such a backend share it. The test
//! program that takes it has `support/kube.rs` as its module `kube`.

#![allow(dead_code)]

use openseat_exec::backend::BoxFuture;
use openseat_exec::kubernetes::pod::{PodKind, build};
use openseat_exec::kubernetes::probes::{
    MARKER, Opened, PodProbes, ProbeFault, ProbePod, ProbeRun, Work,
};
use openseat_exec::kubernetes::protect::{DryRun, Facts, NamespaceSeen, RightAnswer, RightSeen};
use openseat_exec::kubernetes::uids::UidClaims;
use openseat_exec::remote::cluster::Terminated;
use openseat_exec::remote::machine::reason;
use openseat_types::helper_protocol::ProbeOutcome;
use openseat_types::id::InstanceId;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const SPACE_UIDS: (u32, u32) = (100_000, 165_535);
pub const BUILD_UIDS: (u32, u32) = (170_000, 170_999);
pub const NAME_SERVICE: &str = "127.0.0.1:53";
/// The cluster's API, as a pod names it.
pub const API: &str = "127.0.0.1:6443";
/// The range the pods, the Hub and the API of the scripted world are in.
pub const CLUSTER_RANGE: &str = "127.0.0.0/8";
/// A range where nothing listens.
pub const EMPTY_RANGE: &str = "198.51.100.0/24";
pub const AGENT_ID: &str =
    "sha256:a9e17c0f3e9d7b4a6c8e2f1d0b3a5c7e9f1b3d5f7a9c0e2a4c6e8f0b2d4f6a80";
pub const IMAGE_ID: &str =
    "sha256:b116e1f5a0c9d4e2a7b3c8d6e5f40112233445566778899aabbccddeeff00112";
pub const INDEX: &str = "registry.example.com/apps/python@sha256:1111111111111111111111111111111111111111111111111111111111111111";
pub const PLATFORM: &str = "registry.example.com/apps/python@sha256:2222222222222222222222222222222222222222222222222222222222222222";
pub const OTHER_ARCH: &str = "registry.example.com/apps/python@sha256:3333333333333333333333333333333333333333333333333333333333333333";

/// What a check pod of one image shows.
#[derive(Clone, Default)]
pub struct Shown {
    pub id: Option<String>,
    pub field: Option<String>,
    /// The application container's `imageID`.
    pub digest_ref: Option<String>,
    /// The launcher's own exec failed with this errno.
    pub exec_failed: Option<String>,
    pub answer: Option<Value>,
}

/// A cluster as the probes see it.
#[derive(Clone)]
pub struct World {
    pub version: String,
    pub policies: Vec<Value>,
    /// The admission rules refuse a pod that breaks one.
    pub rules: bool,
    /// The API answers dry runs at all.
    pub api: bool,
    /// A network plug-in enforces the policies.
    pub network: bool,
    /// The pods without the network have no route at all.
    pub no_route: bool,
    /// The pod with the network cannot connect to the name service.
    pub name_service_down: bool,
    /// The Hub cannot connect to its own listener at its address.
    pub hub_unreachable: bool,
    /// The Hub cannot connect to a pod's agent at its address.
    pub agent_unreachable: bool,
    /// Something listens in [`EMPTY_RANGE`] and answers the Hub.
    pub range_listens: bool,
    /// The rules let a pod with the network into [`EMPTY_RANGE`].
    pub range_open: bool,
    /// A pod with the network reaches the API: its own address is in no
    /// excluded range, and the plug-in judges after the translation.
    pub api_open: bool,
    /// An agent answers a peer that has no certificate.
    pub agent_answers_anyone: bool,
    /// The application sees the agent's processes (a negative case of
    /// C49 that passes).
    pub agent_visible: bool,
    /// The probe of the processes sees none.
    pub no_processes: bool,
    /// A workload cannot signal its own child.
    pub signals_refused: bool,
    /// The launcher is refused the signal of a stop.
    pub stop_refused: bool,
    /// The workload of the stop's probe does not block `TERM`.
    pub term_not_blocked: bool,
    /// Another pod's directory can be read.
    pub files_open: bool,
    /// The whole volume is mounted: the Hub's marker at its root opens.
    pub volume_whole: bool,
    /// A user namespace can be made.
    pub userns_open: bool,
    /// The workload runs as another user id than the planned one.
    pub other_uid: bool,
    /// The container's `cpu.max`.
    pub cpu_max: String,
    pub label: String,
    /// The id of the agent's image, in every pod's status.
    pub agent_id: Option<String>,
    pub images: BTreeMap<String, Shown>,
    /// The first probe pod cannot be made.
    pub fault: Option<ProbeFault>,
    /// Pods are not shown gone after their deletion.
    pub linger: bool,
    /// The user ids the pods the cluster has run as.
    pub check_uids: BTreeSet<u32>,
    pub opened: Vec<ProbePod>,
    pub dry_runs: usize,
    /// What `check` asks beside the probes (piece 6.1-F): the Hub's
    /// account may read secrets; it may not list pods; the namespace's
    /// own object, `None` when the account may not read it; admission
    /// adds a container to every pod; the runtime class of the probe
    /// does not exist; the volume's mount as each pod's agent reports it
    /// (type, options, the file system's options); the node of the pods.
    pub secrets_readable: bool,
    pub pods_refused: bool,
    pub namespace: Option<Value>,
    pub sidecar: bool,
    pub class_missing: bool,
    pub mount: Option<(String, String, String)>,
    pub node: Option<String>,
    /// The namespace's own object cannot be read: the API's error.
    pub namespace_error: Option<String>,
    /// The memory probe's process ends short of what it asked for, and
    /// no kill for memory is counted: its control fails.
    pub memory_uncounted: bool,
    /// How many pods of the memory probe, from the first, end as a
    /// container killed whole whose end containerd reports as `Error`:
    /// 137, no answer, and no word of the launcher.
    pub memory_silent: usize,
    /// The network policies cannot be listed.
    pub policies_unreadable: bool,
    /// The API drops every setting a breaking pod carries before
    /// admission: no case can be asked.
    pub settings_dropped: bool,
    /// The Hub reaches its agents through a relay (`agent_route =
    /// "relay"`, C87), whose exposed address is [`RELAY`].
    pub relay: bool,
}

/// The relay's exposed address, as the Hub's host reaches it.
pub const RELAY: &str = "127.0.0.1:7444";

pub fn namespace_of(labels: Value) -> Value {
    json!({"metadata": {"name": "openseat-content", "labels": labels}})
}

pub fn chart_labels() -> Value {
    json!({
        "pod-security.kubernetes.io/enforce": "restricted",
        "istio-injection": "disabled",
        "istio.io/dataplane-mode": "none",
        "kuma.io/sidecar-injection": "disabled",
    })
}

pub fn policies(except: &[&str]) -> Vec<Value> {
    vec![json!({
        "metadata": {"name": "openseat-content", "uid": "p-1", "generation": 1},
        "spec": {"egress": [{"to": [{"ipBlock": {"cidr": "0.0.0.0/0", "except": except}}]}]},
    })]
}

impl World {
    pub fn sound() -> World {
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
            api_open: false,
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
            namespace_error: None,
            memory_uncounted: false,
            memory_silent: 0,
            policies_unreadable: false,
            settings_dropped: false,
            relay: false,
        }
    }

    /// Whether something listens at `target`.
    pub fn listens(&self, target: &str) -> bool {
        let address: SocketAddr = target.parse().unwrap();
        // The pods, the Hub's listener, the name service and the API are
        // all at the loopback address here.
        address.ip().is_loopback() || self.range_listens
    }

    /// What a connection from `pod` to `target` gives: `Ok` when it is
    /// made, or the kernel's error.
    pub fn connect(&self, pod: &ProbePod, target: &str) -> Result<(), &'static str> {
        let address: SocketAddr = target.parse().unwrap();
        let let_through = !self.network
            || (pod.network_open && target == NAME_SERVICE && !self.name_service_down)
            || (pod.network_open && !address.ip().is_loopback() && self.range_open)
            || (pod.network_open && target == API && self.api_open);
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
pub struct Scripted(pub Arc<Mutex<World>>, pub Arc<tempfile::TempDir>);

impl Scripted {
    pub fn new(world: World) -> Scripted {
        Scripted(
            Arc::new(Mutex::new(world)),
            Arc::new(tempfile::tempdir().unwrap()),
        )
    }
    /// The claims of `build_uids` in the directory `name`: one handle
    /// is one Hub process, and two of one name share what is claimed.
    pub fn claims_at(&self, name: &str) -> Arc<UidClaims> {
        Arc::new(UidClaims::new(self.1.path().join(name), BUILD_UIDS))
    }
    /// Claims that nothing else shares.
    pub fn claims(&self) -> Arc<UidClaims> {
        self.claims_at(InstanceId::new().as_str())
    }
    pub fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
    pub fn good(&self) -> Value {
        build(&crate::kube::settings(), &crate::kube::plan(PodKind::Check)).unwrap()
    }
    /// What the launcher of `pod` answers to one probe.
    pub fn answer(&self, world: &World, pod: &ProbePod, probe: &[String]) -> Value {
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
                "oom_kill_before": 0, "oom_kill_after": u8::from(!world.memory_uncounted)}),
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
                    let memory = probes.iter().any(|p| p[0] == "memory");
                    if memory && world.memory_silent > 0 {
                        self.world().memory_silent -= 1;
                        run.answers.retain(|a| a["probe"] != "memory");
                        run.terminated = Some(Terminated {
                            code: 137,
                            reason: "Error".to_owned(),
                            finished_ms: 0,
                        });
                    } else if memory && !world.memory_uncounted {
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
                    run.image_digest_ref = shown.digest_ref;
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
            } else if world.settings_dropped && *pod != self.good() {
                // An admitted object that keeps nothing of what was sent.
                DryRun::Admitted(json!({"metadata": pod["metadata"]}))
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
        Box::pin(async {
            let world = self.world();
            if world.policies_unreadable {
                Err("the cluster's API answered 500".to_owned())
            } else {
                Ok(world.policies.clone())
            }
        })
    }
    fn name_service(&self) -> Option<SocketAddr> {
        NAME_SERVICE.parse().ok()
    }
    fn relay(&self) -> Option<Arc<openseat_exec::remote::relay::RelayAsk>> {
        use openseat_exec::remote::authority::{
            Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE, HubCredentials,
        };
        use openseat_exec::remote::relay::{RelayAsk, RelayRoute};
        if !self.world().relay {
            return None;
        }
        let key = AuthorityKey::generate("scripted").unwrap();
        let creds = HubCredentials::new(
            Authorities::new(AuthoritySet::single(key)),
            "member-a",
            "inst-1",
            DEFAULT_CERT_LIFE,
        );
        let route = RelayRoute::new(RELAY.parse().unwrap(), std::time::Duration::from_secs(1));
        Some(Arc::new(RelayAsk::new(creds, route)))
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
            let world = self.world();
            match (&world.namespace_error, world.namespace.clone()) {
                (Some(why), _) => NamespaceSeen::Unknown(why.clone()),
                (None, Some(object)) => NamespaceSeen::Read(object),
                (None, None) => NamespaceSeen::NoRight,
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
    pub fn rights_seen(&self) -> Vec<RightSeen> {
        let world = self.world();
        let right = |what: &str, given: bool, allowed: bool| RightSeen {
            what: what.to_owned(),
            given,
            newer: what.contains("namespaces"),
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
                "get secrets in the content namespace",
                false,
                world.secrets_readable,
            ),
            right("get nodes in the whole cluster", false, false),
            right(
                "get namespaces `openseat-content` (the content namespace's own object, for \
                 its labels)",
                true,
                world.namespace.is_some(),
            ),
        ]
    }
}
