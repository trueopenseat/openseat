//! What the tests of the `kubernetes` module share: a backend's settings,
//! a plan of each kind of pod, and the fixtures.
//!
//! Where the fixtures come from. None of the files beside
//! `fixtures/kubernetes/recorded/` was read from a cluster:
//!
//! * `pod-planned.json` is the builder's own pod, as it is sent;
//! * the other `pod-*.json` are that pod with what an API server adds,
//!   *modelled* here ([`admitted`], [`pod_fixtures`]) after the list of
//!   defaulted fields and the status texts in the results of the design's
//!   experiments (U-E6, U-E8, U-E9); only those quoted texts are the
//!   cluster's own words;
//! * `events-*.json`, `refusals.json` and `watch-*.json` are written by
//!   hand in the API's shape.
//!
//! `fixtures/kubernetes/recorded/` is for what a cluster answered, written
//! by `tests/cluster/kubernetes/chart-tests.sh` (see
//! `the_pod_a_cluster_admitted_is_the_pod_that_was_sent`).

#![allow(dead_code)]

use openseat_exec::kubernetes::pod::{Content, ImageLayout, Mount, PodKind, Settings, build};
use openseat_exec::remote::cluster::{Expected, PodPlan, PodShape};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const AGENT_IMAGE: &str = "registry.example.com/openseat/agent@sha256:5a1c0f3e9d7b4a6c8e2f1d0b3a5c7e9f1b3d5f7a9c0e2a4c6e8f0b2d4f6a8c0e";
pub const APP_IMAGE: &str = "registry.example.com/openseat/apps/python@sha256:9f2e4d6c8b0a1f3e5d7c9b1a3f5e7d9c0b2a4f6e8d0c2b4a6f8e0d2c4b6a8f0e";
/// The application image's id, as a node reports it (C58).
pub const APP_IMAGE_ID: &str =
    "sha256:b116e1f5a0c9d4e2a7b3c8d6e5f40112233445566778899aabbccddeeff00112";
pub const POD_UID: &str = "6f1b2a54-6c0d-4b53-9b53-0a3c1f1f8e21";
pub const DATA: &str = "/var/lib/openseat";

pub fn settings() -> Settings {
    Settings {
        namespace: "openseat-content".to_owned(),
        volume_claim: "openseat-data".to_owned(),
        agent_image: AGENT_IMAGE.to_owned(),
        architecture: "amd64".to_owned(),
        apparmor_profile: "openseat-content-1".to_owned(),
        agent_cpu_limit: None,
        image_pull_secrets: Vec::new(),
        volume_group: 99_000,
        base: None,
        layout: ImageLayout::default(),
        agent_port: 7443,
        name_service: None,
        epoch_floor: None,
        relay: None,
        launcher_wait: 60,
    }
}

fn at(sub: &str) -> PathBuf {
    Path::new(DATA).join(sub)
}

/// A plan as the machine hands it to the cluster: its own parts filled
/// in, and the kind's content.
pub fn plan(kind: PodKind) -> PodPlan {
    let log = match kind {
        PodKind::Build => Mount::build_log("b-5", &at("logs/builds/b-5")),
        PodKind::Run => Mount::run_log("r-9", &at("logs/runs/r-9")),
        _ => Mount::instance_log("i-0001", &at("logs/instances/i-0001.log")),
    };
    let log_dir = log.path().to_path_buf();
    let mut mounts = match kind {
        PodKind::Service => vec![
            Mount::bundle("7", "b-12", &at("bundles/7/b-12")),
            Mount::environment("py-3f9a", &at("envs/py-3f9a")),
            Mount::space_data("7", &at("spaces/7/data")),
        ],
        PodKind::Run => vec![
            Mount::bundle("7", "b-12", &at("bundles/7/b-12")),
            Mount::environment("py-3f9a", &at("envs/py-3f9a")),
            Mount::space_data("7", &at("spaces/7/data")),
            Mount::run_work("r-9", &at("runs/r-9/work")),
            Mount::run_output("r-9", &at("runs/r-9/output")),
        ],
        // §5: a build pod has the environment it makes, and no bundle.
        PodKind::Build => vec![Mount::environment_build(
            "py-3f9a",
            "c-77",
            &at("envs/py-3f9a.c-77"),
        )],
        PodKind::Check => Vec::new(),
        PodKind::Maintenance => vec![Mount::space_data("7", &at("spaces/7/data"))],
    };
    mounts.push(log);
    let labels: BTreeMap<String, String> = [
        ("openseat.io/installation", "inst-1"),
        ("openseat.io/backend", "k8s"),
        ("openseat.io/instance", "i-0001"),
        ("openseat.io/owner", "openseat-hub-0"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    PodPlan {
        name: "openseat-pod-i-0001".to_owned(),
        instance_id: "i-0001".to_owned(),
        labels,
        nonce: "0123456789abcdef0123456789abcdef".to_owned(),
        installation: "inst-1".to_owned(),
        authorities: vec![
            "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIUexampleexampleexampleexample\n-----END CERTIFICATE-----\n"
                .to_owned(),
        ],
        uid: 100_007,
        command: vec!["/app/start".to_owned()],
        workdir: if kind == PodKind::Build {
            at("envs/py-3f9a.c-77")
        } else {
            at("bundles/7/b-12")
        },
        app_socket: PathBuf::from("/run/openseat/app.sock"),
        hub_socket: None,
        run_dir: PathBuf::from("/run/openseat"),
        log_dir,
        shape: PodShape {
            containers: vec!["launcher".to_owned(), "agent".to_owned(), "app".to_owned()],
            volumes: vec!["shared".to_owned(), "tmp".to_owned(), "data".to_owned()],
            uid: 100_007,
            fixed: BTreeMap::new(),
        },
        expected: Expected {
            uid: Some(100_007),
            gid: Some(99_000),
            ..Default::default()
        },
        content: Some(Arc::new(Content {
            kind,
            space: if kind == PodKind::Check { String::new() } else { "7".to_owned() },
            version: if kind == PodKind::Check { String::new() } else { "31".to_owned() },
            network_open: kind == PodKind::Service || kind == PodKind::Run,
            spec_hash: "c0ffee00".repeat(8),
            image: APP_IMAGE.to_owned(),
            memory_bytes: 512 * 1024 * 1024,
            cpu_millis: 500,
            mounts,
            proxy_port: (kind == PodKind::Build).then_some(3128),
            active_deadline_seconds: None,
        })),
    }
}

pub fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/kubernetes")
        .join(name)
}

pub fn fixture_text(name: &str) -> String {
    std::fs::read_to_string(fixture_path(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

pub fn fixture(name: &str) -> Value {
    serde_json::from_str(&fixture_text(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// A model of the pod as an API server answers a create (Kubernetes
/// 1.37): what was sent, and the fields it sets by defaulting, as Step 0
/// listed them (U-E6), with the server's own book-keeping. It is written
/// here, not read from a cluster.
pub fn admitted(sent: &Value) -> Value {
    let mut pod = sent.clone();
    let meta = pod["metadata"].as_object_mut().unwrap();
    meta.insert("uid".to_owned(), json!(POD_UID));
    meta.insert("resourceVersion".to_owned(), json!("9071"));
    meta.insert("generation".to_owned(), json!(1));
    meta.insert(
        "creationTimestamp".to_owned(),
        json!("2026-11-03T10:15:02Z"),
    );
    meta.insert(
        "managedFields".to_owned(),
        json!([{
            "manager": "openseat-hub",
            "operation": "Update",
            "apiVersion": "v1",
            "time": "2026-11-03T10:15:02Z",
            "fieldsType": "FieldsV1",
            "fieldsV1": {"f:metadata": {"f:labels": {}}, "f:spec": {}},
        }]),
    );
    let spec = pod["spec"].as_object_mut().unwrap();
    spec.insert("dnsPolicy".to_owned(), json!("ClusterFirst"));
    spec.insert("preemptionPolicy".to_owned(), json!("PreemptLowerPriority"));
    spec.insert("priority".to_owned(), json!(0));
    spec.insert("schedulerName".to_owned(), json!("default-scheduler"));
    spec.insert("serviceAccount".to_owned(), json!("default"));
    spec.insert("serviceAccountName".to_owned(), json!("default"));
    spec.insert("terminationGracePeriodSeconds".to_owned(), json!(30));
    spec.insert(
        "tolerations".to_owned(),
        json!([
            {"key": "node.kubernetes.io/not-ready", "operator": "Exists", "effect": "NoExecute", "tolerationSeconds": 300},
            {"key": "node.kubernetes.io/unreachable", "operator": "Exists", "effect": "NoExecute", "tolerationSeconds": 300},
        ]),
    );
    for list in ["initContainers", "containers"] {
        for container in spec[list].as_array_mut().unwrap() {
            let c = container.as_object_mut().unwrap();
            c.insert(
                "terminationMessagePath".to_owned(),
                json!("/dev/termination-log"),
            );
            c.insert("terminationMessagePolicy".to_owned(), json!("File"));
        }
    }
    pod["status"] = json!({"phase": "Pending", "qosClass": "Burstable"});
    pod
}

fn conditions(ready: bool) -> Value {
    let state = if ready { "True" } else { "False" };
    json!([
        {"type": "PodReadyToStartContainers", "status": "True", "lastProbeTime": null, "lastTransitionTime": "2026-11-03T10:15:03Z"},
        {"type": "Initialized", "status": "True", "lastProbeTime": null, "lastTransitionTime": "2026-11-03T10:15:03Z"},
        {"type": "Ready", "status": state, "lastProbeTime": null, "lastTransitionTime": "2026-11-03T10:15:04Z"},
        {"type": "ContainersReady", "status": state, "lastProbeTime": null, "lastTransitionTime": "2026-11-03T10:15:04Z"},
        {"type": "PodScheduled", "status": "True", "lastProbeTime": null, "lastTransitionTime": "2026-11-03T10:15:02Z"},
    ])
}

fn first_done() -> Value {
    json!([{
        "name": "launcher",
        "state": {"terminated": {"exitCode": 0, "reason": "Completed", "startedAt": "2026-11-03T10:15:02Z", "finishedAt": "2026-11-03T10:15:03Z", "containerID": "containerd://1c7f0e5a9b3d4f6081a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f701"}},
        "lastState": {},
        "ready": true,
        "restartCount": 0,
        "image": "sha256:2d4f6a8c0e1b3d5f7a9c0e2a4c6e8f0b2d4f6a8c0e5a1c0f3e9d7b4a6c8e2f1d",
        "imageID": AGENT_IMAGE,
        "containerID": "containerd://1c7f0e5a9b3d4f6081a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f701",
        "started": false,
    }])
}

fn running_status() -> Value {
    json!({
        "phase": "Running",
        "qosClass": "Burstable",
        "hostIP": "192.0.2.5",
        "hostIPs": [{"ip": "192.0.2.5"}],
        "podIP": "198.51.100.17",
        "podIPs": [{"ip": "198.51.100.17"}],
        "startTime": "2026-11-03T10:15:02Z",
        "conditions": conditions(true),
        "initContainerStatuses": first_done(),
        "containerStatuses": [
            {
                "name": "agent",
                "state": {"running": {"startedAt": "2026-11-03T10:15:04Z"}},
                "lastState": {},
                "ready": true,
                "restartCount": 0,
                "image": "sha256:2d4f6a8c0e1b3d5f7a9c0e2a4c6e8f0b2d4f6a8c0e5a1c0f3e9d7b4a6c8e2f1d",
                "imageID": AGENT_IMAGE,
                "containerID": "containerd://1c7f0e5a9b3d4f6081a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f702",
                "started": true,
            },
            {
                "name": "app",
                "state": {"running": {"startedAt": "2026-11-03T10:15:04Z"}},
                "lastState": {},
                "ready": true,
                "restartCount": 0,
                "image": APP_IMAGE_ID,
                "imageID": APP_IMAGE,
                "containerID": "containerd://1c7f0e5a9b3d4f6081a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f703",
                "started": true,
            },
        ],
    })
}

/// The file with the builder's pod exactly as it is sent: nothing of the
/// API server's in it. The cluster test sends this file.
pub const PLANNED: &str = "pod-planned.json";

/// Where a cluster's own answers are kept, beside the fixtures.
pub fn recorded_path(name: &str) -> PathBuf {
    fixture_path("recorded").join(name)
}

/// The pod fixtures, by file name: the service pod of [`plan`] as it is
/// sent, and modelled as the API answers it at its creation and in the
/// states the tests need.
pub fn pod_fixtures() -> Vec<(String, Value)> {
    let sent = build(&settings(), &plan(PodKind::Service)).unwrap();
    let created = admitted(&sent);
    let placed = |node: &str| {
        let mut pod = created.clone();
        pod["spec"]["nodeName"] = json!(node);
        pod["metadata"]["resourceVersion"] = json!("9079");
        pod
    };

    let mut running = placed("node-1");
    running["status"] = running_status();

    // U-E9: the application killed for memory under the launcher. The pod
    // stays `Running` while the agent's container runs.
    let mut killed = running.clone();
    killed["status"]["containerStatuses"][1]["state"] = json!({"terminated": {
        "exitCode": 137, "reason": "OOMKilled",
        "startedAt": "2026-11-03T10:15:04Z", "finishedAt": "2026-11-03T10:21:40Z",
        "containerID": "containerd://1c7f0e5a9b3d4f6081a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f703",
    }});
    killed["status"]["containerStatuses"][1]["ready"] = json!(false);
    killed["status"]["containerStatuses"][1]["started"] = json!(false);
    killed["status"]["conditions"] = conditions(false);

    let mut unschedulable = created.clone();
    unschedulable["status"]["conditions"] = json!([{
        "type": "PodScheduled", "status": "False", "reason": "Unschedulable",
        "lastProbeTime": null, "lastTransitionTime": "2026-11-03T10:15:02Z",
        "message": "0/1 nodes are available: 1 node(s) didn't match Pod's node affinity/selector. preemption: 0/1 nodes are available: 1 Preemption is not helpful for scheduling.",
    }]);

    // U-E8: a digest the registry does not have.
    let mut pull = placed("node-1");
    pull["status"] = running_status();
    pull["status"]["phase"] = json!("Pending");
    pull["status"]["conditions"] = conditions(false);
    pull["status"]["containerStatuses"][1] = json!({
        "name": "app",
        "state": {"waiting": {
            "reason": "ImagePullBackOff",
            "message": format!("Back-off pulling image \"{APP_IMAGE}\": ErrImagePull: rpc error: code = NotFound desc = failed to pull and unpack image \"{APP_IMAGE}\": failed to resolve reference \"{APP_IMAGE}\": {APP_IMAGE}: not found"),
        }},
        "lastState": {},
        "ready": false,
        "restartCount": 0,
        "image": APP_IMAGE,
        "imageID": "",
        "started": false,
    });

    // The kubelet refuses the pod for its AppArmor profile (C49).
    let mut kubelet = placed("node-2");
    kubelet["status"] = json!({
        "phase": "Failed",
        "qosClass": "Burstable",
        "reason": "AppArmor",
        "message": "Pod Cannot enforce AppArmor: profile \"openseat-content-1\" is not loaded",
        "startTime": "2026-11-03T10:20:10Z",
    });

    // The runtime refuses to make the first container under it.
    let mut runtime = placed("node-2");
    runtime["status"] = json!({
        "phase": "Pending",
        "qosClass": "Burstable",
        "hostIP": "192.0.2.6",
        "hostIPs": [{"ip": "192.0.2.6"}],
        "startTime": "2026-11-03T10:20:10Z",
        "conditions": [
            {"type": "Initialized", "status": "False", "reason": "ContainersNotInitialized", "message": "containers with incomplete status: [launcher]", "lastProbeTime": null, "lastTransitionTime": "2026-11-03T10:20:10Z"},
            {"type": "PodScheduled", "status": "True", "lastProbeTime": null, "lastTransitionTime": "2026-11-03T10:20:10Z"},
        ],
        "initContainerStatuses": [{
            "name": "launcher",
            "state": {"waiting": {
                "reason": "CreateContainerError",
                "message": "failed to generate container \"5d0c9a1e4b7f\" spec: failed to generate apparmor spec opts: apparmor profile not found openseat-content-1",
            }},
            "lastState": {},
            "ready": false,
            "restartCount": 0,
            "image": AGENT_IMAGE,
            "imageID": "",
            "started": false,
        }],
        "containerStatuses": [
            {"name": "agent", "state": {"waiting": {"reason": "PodInitializing"}}, "lastState": {}, "ready": false, "restartCount": 0, "image": AGENT_IMAGE, "imageID": "", "started": false},
            {"name": "app", "state": {"waiting": {"reason": "PodInitializing"}}, "lastState": {}, "ready": false, "restartCount": 0, "image": APP_IMAGE, "imageID": "", "started": false},
        ],
    });

    let mut evicted = placed("node-1");
    evicted["status"] = json!({
        "phase": "Failed",
        "qosClass": "Burstable",
        "reason": "Evicted",
        "message": "The node was low on resource: memory. Threshold quantity: 100Mi, available: 81360Ki. Container app was using 410Mi, request is 512Mi, has larger consumption of memory. ",
        "startTime": "2026-11-03T10:15:02Z",
    });

    [
        (PLANNED, sent.clone()),
        ("pod-admitted.json", created.clone()),
        ("pod-running.json", running),
        ("pod-oomkilled.json", killed),
        ("pod-unschedulable.json", unschedulable),
        ("pod-image-pull.json", pull),
        ("pod-apparmor-kubelet.json", kubelet),
        ("pod-apparmor-runtime.json", runtime),
        ("pod-evicted.json", evicted),
    ]
    .into_iter()
    .map(|(name, pod)| (name.to_owned(), pod))
    .collect()
}

/// A page of a pod list as the API answers it: the items, the version the
/// list was read at, and the token for the next page, if there is one.
pub fn pod_page(
    items: &[Value],
    version: &str,
    next: Option<&str>,
    remaining: Option<u64>,
) -> Value {
    let mut metadata = json!({"resourceVersion": version});
    if let Some(token) = next {
        metadata["continue"] = json!(token);
    }
    if let Some(n) = remaining {
        metadata["remainingItemCount"] = json!(n);
    }
    json!({"kind": "PodList", "apiVersion": "v1", "metadata": metadata, "items": items})
}

/// The running pod under another name, instance and UID, as a list's
/// member: without `apiVersion` and `kind`.
pub fn member(number: usize) -> Value {
    let mut pod = fixture("pod-running.json");
    let object = pod.as_object_mut().unwrap();
    object.remove("apiVersion");
    object.remove("kind");
    pod["metadata"]["name"] = json!(format!("openseat-pod-i-{number:04}"));
    pod["metadata"]["uid"] = json!(format!("6f1b2a54-6c0d-4b53-9b53-{number:012}"));
    pod["metadata"]["labels"]["openseat.io/instance"] = json!(format!("i-{number:04}"));
    pod
}
