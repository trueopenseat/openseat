//! The pod of a plan, the comparison of C28 and the mapping of the
//! cluster's answers (stage 6, piece 6.1-C), on fixtures shaped as a
//! Kubernetes 1.37 cluster answers.
//!
//! The pod fixtures are the builder's own pod with what the API server
//! adds: the defaulted fields Step 0 recorded (U-E6), and statuses whose
//! reasons and texts Step 0 recorded where it saw them (U-E8, U-E9). They
//! are written by `write_the_pod_fixtures`, an ignored test, so that a
//! change of the builder shows as a change of the files.

#[path = "support/kube.rs"]
mod kube;

use kube::{fixture, plan, settings};
use openseat_exec::kubernetes::compare::{ANNOTATION_LIMIT_RANGER, differences};
use openseat_exec::kubernetes::mapping::{
    events_of, failure_reason, pod_of, time_ms, waiting_of_events, waiting_reason,
};
use openseat_exec::kubernetes::pod::{self, Mount, PodKind, Settings, build};
use openseat_exec::kubernetes::{ApiError, Refusal};
use openseat_exec::remote::cluster::{PodFailure, Waiting};
use openseat_exec::remote::machine::reason;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

fn fields(planned: &Value, admitted: &Value) -> Vec<String> {
    differences(planned, admitted)
        .into_iter()
        .map(|d| d.field)
        .collect()
}

fn mounts_of<'a>(pod: &'a Value, container: &str) -> Vec<&'a Value> {
    ["/spec/initContainers", "/spec/containers"]
        .iter()
        .filter_map(|p| pod.pointer(p).and_then(Value::as_array))
        .flatten()
        .filter(|c| c["name"] == container)
        .filter_map(|c| c["volumeMounts"].as_array())
        .flatten()
        .collect()
}

// ---------------------------------------------------------------------
// The builder (§2).

#[test]
fn a_service_pod_is_the_pod_of_section_2() {
    let pod = build(&settings(), &plan(PodKind::Service)).unwrap();
    assert_eq!(pod["metadata"]["name"], "openseat-pod-i-0001");
    assert_eq!(pod["metadata"]["namespace"], "openseat-content");
    let labels = &pod["metadata"]["labels"];
    assert_eq!(labels["openseat.io/installation"], "inst-1");
    assert_eq!(labels["openseat.io/backend"], "k8s");
    assert_eq!(labels["openseat.io/owner"], "openseat-hub-0");
    assert_eq!(labels["openseat.io/instance"], "i-0001");
    assert_eq!(labels["openseat.io/kind"], "service");
    assert_eq!(labels["openseat.io/space"], "7");
    assert_eq!(labels["openseat.io/version"], "31");
    assert_eq!(labels["openseat.io/network"], "open");
    assert_eq!(
        pod["metadata"]["annotations"]["openseat.io/instance"],
        "i-0001"
    );
    assert_eq!(
        pod["metadata"]["annotations"]["openseat.io/spec-hash"]
            .as_str()
            .unwrap()
            .len(),
        64
    );

    let spec = &pod["spec"];
    // Three containers, none restarted by the cluster.
    assert_eq!(spec["initContainers"].as_array().unwrap().len(), 1);
    assert_eq!(spec["initContainers"][0]["name"], "launcher");
    let names: Vec<&str> = spec["containers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["agent", "app"]);
    assert_eq!(spec["restartPolicy"], "Never");
    // No token, and nothing of what the design forbids (C49, C56, C57).
    assert_eq!(spec["automountServiceAccountToken"], false);
    assert!(spec.get("shareProcessNamespace").is_none());
    assert!(spec.get("hostUsers").is_none());
    assert!(spec.get("serviceAccountName").is_none());
    let security = &spec["securityContext"];
    assert!(security.get("fsGroup").is_none());
    assert!(security.get("fsGroupChangePolicy").is_none());
    assert_eq!(security["runAsUser"], 100_007);
    assert_eq!(security["runAsNonRoot"], true);
    assert_eq!(security["runAsGroup"], 99_000);
    assert_eq!(security["supplementalGroups"], json!([99_000]));
    assert_eq!(security["seccompProfile"]["type"], "RuntimeDefault");
    // The AppArmor profile at pod level, and its node selector (C49).
    assert_eq!(
        security["appArmorProfile"],
        json!({"type": "Localhost", "localhostProfile": "openseat-content-1"})
    );
    assert_eq!(
        spec["nodeSelector"],
        json!({
            "kubernetes.io/arch": "amd64",
            "apparmor.openseat.io/openseat-content-1": "loaded",
        })
    );
    for container in spec["initContainers"]
        .as_array()
        .unwrap()
        .iter()
        .chain(spec["containers"].as_array().unwrap())
    {
        let c = &container["securityContext"];
        assert_eq!(c["allowPrivilegeEscalation"], false);
        assert_eq!(c["readOnlyRootFilesystem"], true);
        assert_eq!(c["capabilities"], json!({"drop": ["ALL"]}));
        assert!(c.get("appArmorProfile").is_none());
        assert!(container.get("env").is_none(), "no environment in the pod");
        assert_eq!(container["imagePullPolicy"], "IfNotPresent");
    }
    // The shared directory in memory, /tmp on the node's disk, both
    // bounded.
    assert_eq!(
        spec["volumes"],
        json!([
            {"name": "shared", "emptyDir": {"medium": "Memory", "sizeLimit": "16Mi"}},
            {"name": "tmp", "emptyDir": {"sizeLimit": "1Gi"}},
            {"name": "data", "persistentVolumeClaim": {"claimName": "openseat-data"}},
        ])
    );
    // The agent's resources (C50): no CPU limit.
    let agent = &spec["containers"][0];
    assert_eq!(agent["image"], settings().agent_image);
    assert_eq!(agent["resources"]["requests"]["cpu"], "100m");
    assert_eq!(agent["resources"]["requests"]["memory"], "64Mi");
    assert_eq!(agent["resources"]["limits"]["memory"], "64Mi");
    assert!(agent["resources"]["limits"].get("cpu").is_none());
    assert_eq!(
        agent["ports"],
        json!([{"name": "agent", "containerPort": 7443, "protocol": "TCP"}])
    );
    let args: Vec<&str> = agent["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    for pair in [
        ["--instance", "i-0001"],
        ["--nonce", "0123456789abcdef0123456789abcdef"],
        ["--installation", "inst-1"],
        ["--app-socket", "/run/openseat/app.sock"],
        ["--launcher-socket", "/run/openseat/agent.sock"],
        ["--log-dir", "/var/lib/openseat/logs/instances/i-0001.log"],
    ] {
        assert!(args.windows(2).any(|w| w == pair), "{pair:?} in {args:?}");
    }
    assert_eq!(args.iter().filter(|a| **a == "--authority").count(), 1);
    // The application: the launcher first, the spec's sizes as request
    // and limit.
    let app = &spec["containers"][1];
    assert_eq!(app["image"], plan(PodKind::Service).content.unwrap().image);
    assert_eq!(app["command"][0], "/run/openseat/openseat-launcher");
    assert_eq!(app["command"][1], "exec");
    let command = app["command"].as_array().unwrap();
    assert_eq!(command[command.len() - 2], "--");
    assert_eq!(command[command.len() - 1], "/app/start");
    assert_eq!(app["resources"]["requests"], app["resources"]["limits"]);
    assert_eq!(app["resources"]["limits"]["memory"], "536870912");
    assert_eq!(app["resources"]["limits"]["cpu"], "500m");
    assert_eq!(app["resources"]["limits"]["ephemeral-storage"], "1Gi");
    // The first container copies the launcher to where the application
    // starts it.
    let first = &spec["initContainers"][0];
    assert_eq!(first["image"], settings().agent_image);
    assert_eq!(
        first["command"].as_array().unwrap().last().unwrap(),
        "/run/openseat/openseat-launcher"
    );
}

#[test]
fn every_application_mount_is_also_the_agents_and_logs_are_the_agents_only() {
    for kind in [PodKind::Service, PodKind::Run, PodKind::Build] {
        let pod = build(&settings(), &plan(kind)).unwrap();
        let agent = mounts_of(&pod, "agent");
        let app = mounts_of(&pod, "app");
        let claim = |m: &&&Value| m["name"] == "data";
        assert!(app.iter().filter(claim).count() >= 1, "{kind:?}");
        for mount in app.iter().filter(claim) {
            // C55: the same directory, read-only where the application's
            // is.
            assert!(
                agent.iter().any(|a| a == mount),
                "{kind:?}: {mount} is not in the agent's container"
            );
        }
        let logs: Vec<_> = agent
            .iter()
            .filter(|m| {
                m["subPath"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("logs/"))
            })
            .collect();
        assert_eq!(logs.len(), 1, "{kind:?}");
        assert!(
            !app.iter().any(|m| m["subPath"]
                .as_str()
                .is_some_and(|s| s.starts_with("logs/"))),
            "{kind:?}: the log is in the application's container"
        );
        // Both have the shared directory; only the application has /tmp.
        assert!(agent.iter().any(|m| m["name"] == "shared"));
        assert!(app.iter().any(|m| m["name"] == "shared"));
        assert!(
            app.iter()
                .any(|m| m["name"] == "tmp" && m["mountPath"] == "/tmp")
        );
        assert!(!agent.iter().any(|m| m["name"] == "tmp"));
        // No mount of the claim is whole, and none uses an expression.
        for m in agent.iter().chain(&app).filter(claim) {
            assert!(m["subPath"].as_str().is_some_and(|s| !s.is_empty()));
            assert!(m.get("subPathExpr").is_none());
        }
    }
    // What is read-only and what is not.
    let pod = build(&settings(), &plan(PodKind::Service)).unwrap();
    let by_sub = |sub: &str| {
        mounts_of(&pod, "app")
            .into_iter()
            .find(|m| m["subPath"] == sub)
            .unwrap()
            .clone()
    };
    assert_eq!(by_sub("bundles/7/b-12")["readOnly"], true);
    assert_eq!(by_sub("envs/py-3f9a")["readOnly"], true);
    assert!(by_sub("spaces/7/data").get("readOnly").is_none());
    // A run's marks are the agent's only.
    let run = build(&settings(), &plan(PodKind::Run)).unwrap();
    assert!(
        mounts_of(&run, "app")
            .iter()
            .any(|m| m["subPath"] == "runs/r-9/work")
    );
    assert!(
        mounts_of(&run, "app")
            .iter()
            .any(|m| m["subPath"] == "runs/r-9/output")
    );
    // A build writes its environment under its build name.
    let build_pod = build(&settings(), &plan(PodKind::Build)).unwrap();
    let env = mounts_of(&build_pod, "app")
        .into_iter()
        .find(|m| m["subPath"] == "envs/py-3f9a.c-77")
        .unwrap();
    assert!(env.get("readOnly").is_none());
    assert_eq!(
        build_pod["metadata"]["labels"]["openseat.io/network"],
        "deny"
    );
    let args = build_pod["spec"]["containers"][0]["args"]
        .as_array()
        .unwrap();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--proxy-port" && w[1] == "3128")
    );
}

/// The chart's default `subPathPattern`, from its values.
fn chart_pattern() -> String {
    let values = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/kubernetes/openseat-hub/values.yaml"),
    )
    .unwrap();
    let line = values
        .lines()
        .find(|l| l.trim_start().starts_with("subPathPattern:"))
        .expect("the chart's values name a subPathPattern");
    let (_, value) = line.split_once(':').unwrap();
    value.trim().trim_matches('\'').to_owned()
}

/// Every end at which the pattern from `at` on can stop in `input` from
/// `from` on. The pattern's language is what the chart uses: text, groups
/// with alternatives, and `{name}` for one path component.
fn ends(pattern: &[char], at: usize, input: &[char], from: usize) -> Vec<usize> {
    let Some(c) = pattern.get(at) else {
        return vec![from];
    };
    match c {
        '(' => {
            // The alternatives of this group, and where it closes.
            let mut depth = 0;
            let mut starts = vec![at + 1];
            let mut close = at;
            for (i, c) in pattern.iter().enumerate().skip(at) {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = i;
                            break;
                        }
                    }
                    '|' if depth == 1 => starts.push(i + 1),
                    _ => {}
                }
            }
            assert!(close > at, "a group of the pattern does not close");
            let mut out = Vec::new();
            for (n, start) in starts.iter().enumerate() {
                let end = starts.get(n + 1).map_or(close, |next| next - 1);
                for middle in ends(&pattern[*start..end], 0, input, from) {
                    out.extend(ends(pattern, close + 1, input, middle));
                }
            }
            out
        }
        '{' => {
            let name: String = pattern[at..].iter().take(6).collect();
            assert_eq!(
                name, "{name}",
                "the pattern uses a form this test cannot read"
            );
            let mut out = Vec::new();
            let mut i = from;
            while let Some(c) = input.get(i) {
                let fits = c.is_ascii_alphanumeric() || (i > from && matches!(c, '.' | '_' | '-'));
                if !fits {
                    break;
                }
                i += 1;
                out.extend(ends(pattern, at + 6, input, i));
            }
            out
        }
        '^' | '$' | ')' | '|' | '[' | ']' | '*' | '+' | '?' | '\\' | '.' => {
            panic!("the pattern uses `{c}` where this test cannot read it")
        }
        literal => {
            if input.get(from) == Some(literal) {
                ends(pattern, at + 1, input, from + 1)
            } else {
                Vec::new()
            }
        }
    }
}

fn admitted_by_chart(pattern: &str, sub_path: &str) -> bool {
    let inner = pattern
        .strip_prefix('^')
        .and_then(|p| p.strip_suffix('$'))
        .expect("the pattern matches the whole sub-path");
    let pattern: Vec<char> = inner.chars().collect();
    let input: Vec<char> = sub_path.chars().collect();
    ends(&pattern, 0, &input, 0).contains(&input.len())
}

/// One mount of every kind the builder can make.
fn every_mount() -> Vec<Mount> {
    let at = |sub: &str| format!("/var/lib/openseat/{sub}");
    vec![
        Mount::bundle("7", "b-12", Path::new(&at("bundles/7/b-12"))),
        Mount::environment("py-3f9a", Path::new(&at("envs/py-3f9a"))),
        Mount::environment_build("py-3f9a", "c-77", Path::new(&at("envs/py-3f9a.c-77"))),
        Mount::space_data("7", Path::new(&at("spaces/7/data"))),
        Mount::instance_log("i-0001", Path::new(&at("logs/instances/i-0001.log"))),
        Mount::build_log("b-5", Path::new(&at("logs/builds/b-5"))),
        Mount::run_log("r-9", Path::new(&at("logs/runs/r-9"))),
        Mount::run_work("r-9", Path::new(&at("runs/r-9/work"))),
        Mount::run_output("r-9", Path::new(&at("runs/r-9/output"))),
    ]
}

#[test]
fn every_sub_path_the_builder_emits_matches_the_charts_pattern() {
    let pattern = chart_pattern();
    // The reader of the pattern reads it as the admission rule does.
    for good in [
        "bundles/7/b-12",
        "envs/k",
        "spaces/7/data",
        "logs/runs/r",
        "runs/r/work",
    ] {
        assert!(admitted_by_chart(&pattern, good), "{good}");
    }
    for bad in [
        "",
        "spaces/7",
        "runs/r",
        "runs/r/marks",
        "logs/instances",
        "logs/other/x",
        "envs/k/lib",
        "held/7",
        "outputs/7",
        "moving/7",
        "members/a",
        "builds/b",
        "hub.db",
        "bundles/7",
        "bundles/7/b/c",
        "spaces/7/data/x",
        "spaces/.x/data",
        "spaces/-x/data",
        "../spaces/7/data",
        "spaces//data",
        "envs/",
    ] {
        assert!(!admitted_by_chart(&pattern, bad), "{bad}");
    }
    // Every kind of mount.
    for mount in every_mount() {
        assert!(
            admitted_by_chart(&pattern, mount.sub_path()),
            "the chart's rule refuses `{}`",
            mount.sub_path()
        );
    }
    // And every sub-path of every pod the builder makes.
    for kind in PodKind::ALL {
        let pod = build(&settings(), &plan(kind)).unwrap();
        let mut seen = 0;
        for container in ["launcher", "agent", "app"] {
            for mount in mounts_of(&pod, container) {
                if mount["name"] != "data" {
                    assert!(mount.get("subPath").is_none());
                    continue;
                }
                seen += 1;
                let sub = mount["subPath"].as_str().unwrap();
                assert!(admitted_by_chart(&pattern, sub), "{kind:?}: `{sub}`");
            }
        }
        assert!(
            seen > 0 || kind == PodKind::Check,
            "{kind:?} mounts nothing"
        );
    }
}

#[test]
fn no_mount_lies_beneath_another_and_none_beneath_a_writable_one() {
    // Among everything the builder can emit.
    let all = every_mount();
    for a in &all {
        for b in &all {
            if a.sub_path() == b.sub_path() {
                continue;
            }
            let beneath = b
                .sub_path()
                .strip_prefix(a.sub_path())
                .is_some_and(|rest| rest.starts_with('/'));
            assert!(
                !(a.writable() && beneath),
                "`{}` lies beneath the writable `{}`",
                b.sub_path(),
                a.sub_path()
            );
            assert!(
                !beneath,
                "`{}` lies beneath `{}`",
                b.sub_path(),
                a.sub_path()
            );
        }
    }
    // In every pod it makes, by the places in the pod too.
    for kind in PodKind::ALL {
        let pod = build(&settings(), &plan(kind)).unwrap();
        for container in ["agent", "app"] {
            let mounts = mounts_of(&pod, container);
            for a in &mounts {
                for b in &mounts {
                    let (pa, pb) = (
                        a["mountPath"].as_str().unwrap(),
                        b["mountPath"].as_str().unwrap(),
                    );
                    if pa == pb {
                        assert_eq!(a, b, "two mounts at {pa}");
                        continue;
                    }
                    assert!(
                        !pb.strip_prefix(pa).is_some_and(|r| r.starts_with('/')),
                        "{kind:?}/{container}: {pb} lies beneath {pa}"
                    );
                }
            }
        }
    }
    // And the builder refuses a plan that would nest, or that names a
    // directory the rule does not admit.
    let refused = |mounts: Vec<Mount>, kind: PodKind| {
        let mut p = plan(kind);
        let mut content = (*p.content.take().unwrap()).clone();
        content.mounts = mounts;
        p.content = Some(Arc::new(content));
        build(&settings(), &p).unwrap_err().0
    };
    let d = Path::new("/var/lib/openseat/x");
    let log = || {
        Mount::instance_log(
            "i-0001",
            Path::new("/var/lib/openseat/logs/instances/i-0001.log"),
        )
    };
    for (mounts, why) in [
        (
            vec![
                log(),
                Mount::space_data("7", d),
                Mount::space_data("7", Path::new("/var/lib/openseat/y")),
            ],
            "one beneath the other on the volume",
        ),
        (
            vec![
                log(),
                Mount::space_data("7", d),
                Mount::bundle("7", "b", Path::new("/var/lib/openseat/x/in")),
            ],
            "one beneath the other in the pod",
        ),
        (
            vec![log(), Mount::space_data("7", Path::new("/tmp/data"))],
            "one beneath the other in the pod",
        ),
        (
            vec![
                log(),
                Mount::space_data("7", Path::new("/run/openseat/data")),
            ],
            "one beneath the other in the pod",
        ),
        (vec![log(), Mount::space_data("..", d)], "not a sub-path"),
        (vec![log(), Mount::space_data("a/b", d)], "not a sub-path"),
        (
            vec![log(), Mount::bundle(".hidden", "b", d)],
            "not a sub-path",
        ),
        (vec![log(), Mount::space_data("", d)], "not a sub-path"),
        (
            vec![log(), Mount::space_data("7", Path::new("relative"))],
            "not a plain absolute path",
        ),
        (
            vec![log(), Mount::space_data("7", Path::new("/var/../etc"))],
            "not a plain absolute path",
        ),
        (
            vec![log(), Mount::environment_build("k", "c", d)],
            "only a build pod writes an environment",
        ),
    ] {
        let got = refused(mounts, PodKind::Service);
        assert!(got.contains(why), "{got} (wanted: {why})");
    }
}

#[test]
fn the_agents_cpu_limit_the_architecture_and_the_runtimes_profile() {
    let mut s = settings();
    s.agent_cpu_limit = Some("1500m".to_owned());
    s.architecture = "arm64".to_owned();
    s.apparmor_profile = "runtime-default".to_owned();
    s.image_pull_secrets = vec!["registry-key".to_owned()];
    let pod = build(&s, &plan(PodKind::Service)).unwrap();
    assert_eq!(
        pod["spec"]["containers"][0]["resources"]["limits"]["cpu"],
        "1500m"
    );
    assert_eq!(
        pod["spec"]["initContainers"][0]["resources"]["limits"]["cpu"],
        "1500m"
    );
    assert_eq!(
        pod["spec"]["containers"][0]["resources"]["requests"]["cpu"],
        "100m"
    );
    // The runtime's own profile needs no node label.
    assert_eq!(
        pod["spec"]["nodeSelector"],
        json!({"kubernetes.io/arch": "arm64"})
    );
    assert_eq!(
        pod["spec"]["securityContext"]["appArmorProfile"],
        json!({"type": "RuntimeDefault"})
    );
    assert_eq!(
        pod["spec"]["imagePullSecrets"],
        json!([{"name": "registry-key"}])
    );
}

#[test]
fn the_settings_come_from_the_backend_entry() {
    use openseat_types::config::{BackendConfig, BackendKind};
    let entry = BackendConfig {
        name: "k8s".to_owned(),
        kind: BackendKind::Kubernetes,
        namespace: Some("openseat-content".to_owned()),
        volume_claim: Some("openseat-data".to_owned()),
        agent_image: Some(settings().agent_image),
        architecture: Some("amd64".to_owned()),
        agent_cpu_limit: Some("2".to_owned()),
        ..BackendConfig::unset()
    };
    let s = Settings::from_config(&entry, 99_000, None).unwrap();
    assert_eq!(s.apparmor_profile, "openseat-content-1");
    assert_eq!(s.agent_cpu_limit.as_deref(), Some("2"));
    assert_eq!(s.agent_port, 7443);
    assert_eq!(
        s.profile_node_label().as_deref(),
        Some("apparmor.openseat.io/openseat-content-1")
    );
    let missing = BackendConfig {
        namespace: None,
        ..entry
    };
    assert!(
        Settings::from_config(&missing, 99_000, None)
            .unwrap_err()
            .0
            .contains("namespace")
    );
}

#[test]
fn a_base_definition_gives_its_own_parts_and_never_what_the_hub_sets() {
    let mut s = settings();
    s.base = Some(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": "another-name",
            "namespace": "kube-system",
            "labels": {
                "team": "data",
                "openseat.io/installation": "someone-else",
                "openseat.io/network": "open",
                "openseat.io/kind": "maintenance",
            },
            "annotations": {
                "example.com/cost-centre": "42",
                "openseat.io/instance": "i-9999",
                "container.apparmor.security.beta.kubernetes.io/app": "unconfined",
            },
            "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": "x", "uid": "y"}],
        },
        "spec": {
            "shareProcessNamespace": true,
            "hostUsers": false,
            "hostNetwork": true,
            "hostPID": true,
            "serviceAccountName": "admin",
            "automountServiceAccountToken": true,
            "restartPolicy": "Always",
            "nodeName": "node-9",
            "priorityClassName": "content",
            "runtimeClassName": "gvisor",
            "schedulerName": "batch",
            "nodeSelector": {
                "pool": "content",
                "kubernetes.io/arch": "arm64",
                "apparmor.openseat.io/openseat-content-1": "no",
            },
            "tolerations": [{"key": "pool", "operator": "Equal", "value": "content", "effect": "NoSchedule"}],
            "affinity": {"nodeAffinity": {"requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": [{"matchExpressions": [{"key": "zone", "operator": "In", "values": ["a"]}]}]}}},
            "securityContext": {"runAsUser": 0, "fsGroup": 99000, "fsGroupChangePolicy": "Always", "appArmorProfile": {"type": "Unconfined"}},
            "containers": [{"name": "sidecar", "image": "registry.example.com/other/sidecar:latest"}],
            "initContainers": [{"name": "setup", "image": "registry.example.com/other/setup:latest"}],
            "volumes": [{"name": "host", "hostPath": {"path": "/"}}],
            "imagePullSecrets": [{"name": "theirs"}],
        },
    }));
    let with_base = build(&s, &plan(PodKind::Service)).unwrap();
    let without = build(&settings(), &plan(PodKind::Service)).unwrap();
    let spec = &with_base["spec"];
    // The piece's proof: a base definition with shareProcessNamespace
    // gives a pod without it.
    assert!(spec.get("shareProcessNamespace").is_none());
    for field in [
        "hostUsers",
        "hostNetwork",
        "hostPID",
        "serviceAccountName",
        "nodeName",
    ] {
        assert!(spec.get(field).is_none(), "{field}");
    }
    // What the operator may give.
    assert_eq!(with_base["metadata"]["labels"]["team"], "data");
    assert_eq!(
        with_base["metadata"]["annotations"]["example.com/cost-centre"],
        "42"
    );
    assert_eq!(spec["priorityClassName"], "content");
    assert_eq!(spec["runtimeClassName"], "gvisor");
    assert_eq!(spec["schedulerName"], "batch");
    assert_eq!(
        spec["tolerations"],
        s.base.as_ref().unwrap()["spec"]["tolerations"]
    );
    assert_eq!(
        spec["affinity"],
        s.base.as_ref().unwrap()["spec"]["affinity"]
    );
    assert_eq!(
        spec["nodeSelector"],
        json!({
            "pool": "content",
            "kubernetes.io/arch": "amd64",
            "apparmor.openseat.io/openseat-content-1": "loaded",
        })
    );
    // Everything else is the pod without a base definition, exactly.
    let mut trimmed = with_base.clone();
    trimmed["metadata"]["labels"]
        .as_object_mut()
        .unwrap()
        .remove("team");
    trimmed["metadata"]["annotations"]
        .as_object_mut()
        .unwrap()
        .remove("example.com/cost-centre");
    let spec = trimmed["spec"].as_object_mut().unwrap();
    for field in [
        "priorityClassName",
        "runtimeClassName",
        "schedulerName",
        "tolerations",
        "affinity",
    ] {
        spec.remove(field);
    }
    spec["nodeSelector"].as_object_mut().unwrap().remove("pool");
    assert_eq!(trimmed, without);
}

#[test]
fn a_plan_that_cannot_be_a_pod_is_refused_before_the_cluster_is_asked() {
    let s = settings();
    let mut none = plan(PodKind::Service);
    none.content = None;
    assert!(build(&s, &none).is_err());
    let mut socket = plan(PodKind::Service);
    socket.app_socket = "/elsewhere/app.sock".into();
    assert!(
        build(&s, &socket)
            .unwrap_err()
            .0
            .contains("shared directory")
    );
    let mut label = plan(PodKind::Service);
    label
        .labels
        .insert("openseat.io/owner".to_owned(), "x".repeat(64));
    assert!(build(&s, &label).unwrap_err().0.contains("label"));
    let mut command = plan(PodKind::Service);
    command.command.clear();
    assert!(build(&s, &command).is_err());
    let mut log = plan(PodKind::Service);
    log.log_dir = "/var/lib/openseat/logs/instances/other.log".into();
    assert!(build(&s, &log).unwrap_err().0.contains("log directory"));
    // More than the size of §2.
    let mut large = s.clone();
    large.base =
        Some(json!({"metadata": {"annotations": {"example.com/big": "x".repeat(1024 * 1024)}}}));
    assert!(
        build(&large, &plan(PodKind::Service))
            .unwrap_err()
            .0
            .contains("bytes")
    );
}

// ---------------------------------------------------------------------
// The comparison (C28).

#[test]
fn the_admitted_pod_with_the_defaulted_fields_is_the_planned_pod() {
    let planned = build(&settings(), &plan(PodKind::Service)).unwrap();
    for name in [
        "pod-admitted.json",
        "pod-running.json",
        "pod-oomkilled.json",
    ] {
        let admitted = fixture(name);
        assert_eq!(differences(&planned, &admitted), vec![], "{name}");
    }
    // Exactly the fields Step 0 listed are in the fixture and not in the
    // plan.
    let admitted = fixture("pod-admitted.json");
    for pointer in [
        "/metadata/creationTimestamp",
        "/metadata/generation",
        "/metadata/uid",
        "/spec/dnsPolicy",
        "/spec/preemptionPolicy",
        "/spec/priority",
        "/spec/schedulerName",
        "/spec/serviceAccount",
        "/spec/serviceAccountName",
        "/spec/terminationGracePeriodSeconds",
        "/spec/tolerations",
        "/spec/containers/0/terminationMessagePath",
        "/spec/containers/1/terminationMessagePolicy",
        "/spec/initContainers/0/terminationMessagePath",
        "/status",
    ] {
        assert!(
            admitted.pointer(pointer).is_some(),
            "{pointer} in the fixture"
        );
        assert!(planned.pointer(pointer).is_none(), "{pointer} in the plan");
    }
    // A member of a list carries no apiVersion and kind.
    let mut item = admitted.clone();
    item.as_object_mut().unwrap().remove("apiVersion");
    item.as_object_mut().unwrap().remove("kind");
    assert_eq!(differences(&planned, &item), vec![]);
    // Quantities are compared by their worth: the API answers `1000m` as
    // `1` and a round number of bytes with its suffix.
    let mut s = settings();
    s.agent_cpu_limit = Some("1000m".to_owned());
    let planned = build(&s, &plan(PodKind::Service)).unwrap();
    let mut answered = fixture("pod-admitted.json");
    answered["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!("1");
    answered["spec"]["initContainers"][0]["resources"]["limits"]["cpu"] = json!("1");
    answered["spec"]["containers"][1]["resources"]["limits"]["memory"] = json!("512Mi");
    answered["spec"]["containers"][1]["resources"]["requests"]["memory"] = json!("512Mi");
    answered["spec"]["volumes"][1]["emptyDir"]["sizeLimit"] = json!("1024Mi");
    assert_eq!(differences(&planned, &answered), vec![]);
}

#[test]
fn a_limit_range_that_adds_a_cpu_limit_to_the_agent_is_a_difference_and_is_named() {
    let planned = build(&settings(), &plan(PodKind::Service)).unwrap();
    let mut admitted = fixture("pod-admitted.json");
    admitted["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!("200m");
    admitted["metadata"]["annotations"][ANNOTATION_LIMIT_RANGER] =
        json!("LimitRanger plugin set: cpu limit for container agent");
    let found = differences(&planned, &admitted);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[0].field,
        "spec.containers[agent].resources.limits.cpu"
    );
    assert_eq!(found[0].planned, None);
    assert_eq!(found[0].found.as_deref(), Some("200m"));
    assert_eq!(
        found[0].by.as_deref(),
        Some("LimitRanger plugin set: cpu limit for container agent")
    );
    let text = found[0].to_string();
    assert!(
        text.contains("spec.containers[agent].resources.limits.cpu"),
        "{text}"
    );
    assert!(
        text.contains("LimitRanger plugin set: cpu limit for container agent"),
        "{text}"
    );
    // The annotation alone is another's to add.
    let mut only = fixture("pod-admitted.json");
    only["metadata"]["annotations"][ANNOTATION_LIMIT_RANGER] =
        json!("LimitRanger plugin set: nothing");
    assert_eq!(differences(&planned, &only), vec![]);
}

#[test]
fn what_the_design_forbids_is_a_difference_that_names_its_field() {
    let planned = build(&settings(), &plan(PodKind::Service)).unwrap();
    let change = |edit: &dyn Fn(&mut Value)| {
        let mut admitted = fixture("pod-admitted.json");
        edit(&mut admitted);
        fields(&planned, &admitted)
    };
    // The AppArmor profile, at pod level and at container level (C49).
    assert_eq!(
        change(
            &|p| p["spec"]["securityContext"]["appArmorProfile"]["localhostProfile"] =
                json!("other")
        ),
        ["spec.securityContext.appArmorProfile.localhostProfile"]
    );
    assert_eq!(
        change(&|p| p["spec"]["securityContext"]["appArmorProfile"] = json!({"type": "Unconfined"})),
        [
            "spec.securityContext.appArmorProfile.localhostProfile",
            "spec.securityContext.appArmorProfile.type"
        ]
    );
    assert_eq!(
        change(
            &|p| p["spec"]["containers"][1]["securityContext"]["appArmorProfile"] =
                json!({"type": "RuntimeDefault"})
        ),
        ["spec.containers[app].securityContext.appArmorProfile"]
    );
    assert_eq!(
        change(
            &|p| p["metadata"]["annotations"]["container.apparmor.security.beta.kubernetes.io/app"] =
                json!("unconfined")
        ),
        ["metadata.annotations.container.apparmor.security.beta.kubernetes.io/app"]
    );
    // shareProcessNamespace, whatever its value (C49).
    assert_eq!(
        change(&|p| p["spec"]["shareProcessNamespace"] = json!(true)),
        ["spec.shareProcessNamespace"]
    );
    assert_eq!(
        change(&|p| p["spec"]["shareProcessNamespace"] = json!(false)),
        ["spec.shareProcessNamespace"]
    );
    // fsGroup and its policy (C56).
    assert_eq!(
        change(&|p| p["spec"]["securityContext"]["fsGroup"] = json!(99_000)),
        ["spec.securityContext.fsGroup"]
    );
    assert_eq!(
        change(&|p| p["spec"]["securityContext"]["fsGroupChangePolicy"] = json!("OnRootMismatch")),
        ["spec.securityContext.fsGroupChangePolicy"]
    );
    // hostUsers: false (C57).
    assert_eq!(
        change(&|p| p["spec"]["hostUsers"] = json!(false)),
        ["spec.hostUsers"]
    );
    // An added container, init container, ephemeral container or volume
    // is never accepted.
    let extra = json!({"name": "injected", "image": settings().agent_image});
    assert_eq!(
        change(&|p| p["spec"]["containers"]
            .as_array_mut()
            .unwrap()
            .push(extra.clone())),
        ["spec.containers[injected]"]
    );
    assert_eq!(
        change(&|p| p["spec"]["initContainers"]
            .as_array_mut()
            .unwrap()
            .insert(0, extra.clone())),
        ["spec.initContainers[injected]"]
    );
    assert_eq!(
        change(&|p| p["spec"]["ephemeralContainers"] =
            json!([{"name": "debugger", "image": settings().agent_image}])),
        ["spec.ephemeralContainers"]
    );
    assert_eq!(
        change(&|p| p["spec"]["volumes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "extra", "emptyDir": {}}))),
        ["spec.volumes[extra]"]
    );
    assert_eq!(
        change(&|p| p["spec"]["containers"][1]["volumeMounts"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "data", "mountPath": "/all"}))),
        ["spec.containers[app].volumeMounts[/all]"]
    );
    // The rest of what C28 names.
    assert_eq!(
        change(&|p| p["spec"]["containers"][1]["image"] =
            json!("registry.example.com/openseat/apps/other@sha256:00")),
        ["spec.containers[app].image"]
    );
    assert_eq!(
        change(&|p| p["spec"]["containers"][1]["command"][0] = json!("/bin/sh")),
        ["spec.containers[app].command"]
    );
    assert_eq!(
        change(&|p| p["spec"]["containers"][0]["args"]
            .as_array_mut()
            .unwrap()
            .push(json!("--more"))),
        ["spec.containers[agent].args"]
    );
    assert_eq!(
        change(&|p| p["spec"]["containers"][1]["env"] =
            json!([{"name": "HTTP_PROXY", "value": "http://proxy.example.com"}])),
        ["spec.containers[app].env"]
    );
    assert_eq!(
        change(
            &|p| p["spec"]["containers"][1]["securityContext"]["readOnlyRootFilesystem"] =
                json!(false)
        ),
        ["spec.containers[app].securityContext.readOnlyRootFilesystem"]
    );
    assert_eq!(
        change(
            &|p| p["spec"]["containers"][1]["securityContext"]["capabilities"]["add"] =
                json!(["NET_ADMIN"])
        ),
        ["spec.containers[app].securityContext.capabilities.add"]
    );
    assert_eq!(
        change(&|p| p["spec"]["containers"][1]["resources"]["limits"]["memory"] = json!("1Gi")),
        ["spec.containers[app].resources.limits.memory"]
    );
    assert_eq!(
        change(&|p| {
            // The environment's mount is no longer read-only.
            let mounts = p["spec"]["containers"][1]["volumeMounts"]
                .as_array_mut()
                .unwrap();
            let env = mounts
                .iter_mut()
                .find(|m| m["subPath"] == "envs/py-3f9a")
                .unwrap();
            env.as_object_mut().unwrap().remove("readOnly");
        }),
        ["spec.containers[app].volumeMounts[/var/lib/openseat/envs/py-3f9a].readOnly"]
    );
    assert_eq!(
        change(
            &|p| p["spec"]["containers"][1]["volumeMounts"][2]["subPath"] = json!("spaces/8/data")
        ),
        ["spec.containers[app].volumeMounts[/var/lib/openseat/bundles/7/b-12].subPath"]
    );
    assert_eq!(
        change(&|p| p["spec"]["volumes"][2]["persistentVolumeClaim"]["claimName"] = json!("other")),
        ["spec.volumes[data].persistentVolumeClaim.claimName"]
    );
    assert_eq!(
        change(&|p| p["spec"]["volumes"][0]["emptyDir"]
            .as_object_mut()
            .unwrap()
            .remove("medium")
            .map_or((), |_| ())),
        ["spec.volumes[shared].emptyDir.medium"]
    );
    assert_eq!(
        change(&|p| p["spec"]["serviceAccountName"] = json!("admin")),
        ["spec.serviceAccountName"]
    );
    assert_eq!(
        change(&|p| p["spec"]["automountServiceAccountToken"] = json!(true)),
        ["spec.automountServiceAccountToken"]
    );
    assert_eq!(
        change(&|p| p["spec"]["runtimeClassName"] = json!("other")),
        ["spec.runtimeClassName"]
    );
    assert_eq!(
        change(&|p| p["spec"]["hostNetwork"] = json!(true)),
        ["spec.hostNetwork"]
    );
    assert_eq!(
        change(&|p| p["spec"]["securityContext"]["runAsUser"] = json!(0)),
        ["spec.securityContext.runAsUser"]
    );
    assert_eq!(
        change(&|p| p["spec"]["securityContext"]["supplementalGroups"] = json!([99_000, 0])),
        ["spec.securityContext.supplementalGroups"]
    );
    assert_eq!(
        change(&|p| p["metadata"]["labels"]["openseat.io/network"] = json!("deny")),
        ["metadata.labels.openseat.io/network"]
    );
    assert_eq!(
        change(&|p| p["metadata"]["labels"]
            .as_object_mut()
            .unwrap()
            .remove("openseat.io/owner")
            .map_or((), |_| ())),
        ["metadata.labels.openseat.io/owner"]
    );
    assert_eq!(
        change(&|p| p["spec"]["nodeSelector"]
            .as_object_mut()
            .unwrap()
            .remove("apparmor.openseat.io/openseat-content-1")
            .map_or((), |_| ())),
        ["spec.nodeSelector.apparmor.openseat.io/openseat-content-1"]
    );
    assert_eq!(
        change(&|p| p["spec"]["tolerations"]
            .as_array_mut()
            .unwrap()
            .push(json!({"operator": "Exists"}))),
        ["spec.tolerations"]
    );
    assert_eq!(
        change(&|p| p["metadata"]["finalizers"] = json!(["example.com/hold"])),
        ["metadata.finalizers"]
    );
    assert_eq!(
        change(&|p| p["spec"]["containers"].as_array_mut().unwrap().reverse()),
        ["spec.containers"]
    );
    // What others may add, and what the server sets.
    assert!(change(&|p| p["metadata"]["labels"]["example.com/team"] = json!("data")).is_empty());
    assert!(
        change(&|p| p["metadata"]["annotations"]["example.com/seen"] = json!("yes")).is_empty()
    );
    assert!(change(&|p| p["spec"]["nodeName"] = json!("node-1")).is_empty());
    assert!(
        change(&|p| p["metadata"]["deletionTimestamp"] = json!("2026-11-03T10:30:00Z")).is_empty()
    );
    assert!(change(&|p| p["spec"]["priority"] = json!(1000)).is_empty());
}

#[test]
fn a_plan_made_again_without_authorities_leaves_their_arguments_out() {
    let mut again = plan(PodKind::Service);
    again.authorities.clear();
    let planned = build(&settings(), &again).unwrap();
    let admitted = fixture("pod-admitted.json");
    assert_eq!(differences(&planned, &admitted), vec![]);
    // Every other argument is still compared.
    let mut other = admitted.clone();
    let args = other["spec"]["containers"][0]["args"]
        .as_array_mut()
        .unwrap();
    let nonce = args.iter().position(|a| a == "--nonce").unwrap();
    args[nonce + 1] = json!("ffffffffffffffffffffffffffffffff");
    assert_eq!(fields(&planned, &other), ["spec.containers[agent].args"]);
    // With authorities in the plan, another authority in the pod is a
    // difference.
    let full = build(&settings(), &plan(PodKind::Service)).unwrap();
    let mut swapped = admitted.clone();
    let args = swapped["spec"]["containers"][0]["args"]
        .as_array_mut()
        .unwrap();
    let at = args.iter().position(|a| a == "--authority").unwrap();
    args[at + 1] =
        json!("-----BEGIN CERTIFICATE-----\nsomeone else's\n-----END CERTIFICATE-----\n");
    assert_eq!(fields(&full, &swapped), ["spec.containers[agent].args"]);
}

// ---------------------------------------------------------------------
// The mapping (§6).

#[test]
fn the_recorded_pods_read_as_the_machine_needs_them() {
    let created = pod_of(&fixture("pod-admitted.json"), 7443).unwrap();
    assert_eq!(created.name, "openseat-pod-i-0001");
    assert_eq!(created.uid, "6f1b2a54-6c0d-4b53-9b53-0a3c1f1f8e21");
    assert_eq!(created.labels["openseat.io/instance"], "i-0001");
    assert_eq!(created.created_ms, time_ms("2026-11-03T10:15:02Z").unwrap());
    assert_eq!(created.address, None);
    assert!(!created.agent_running);
    assert_eq!(created.terminated, None);
    assert_eq!(created.waiting, None);
    assert_eq!(created.failure, None);
    assert_eq!(created.node, None);
    assert_eq!(created.shape.containers, ["launcher", "agent", "app"]);
    assert_eq!(created.shape.volumes, ["shared", "tmp", "data"]);
    assert_eq!(created.shape.uid, 100_007);

    let running = pod_of(&fixture("pod-running.json"), 7443).unwrap();
    assert_eq!(running.address, Some("10.42.0.17:7443".parse().unwrap()));
    assert!(running.agent_running);
    assert_eq!(running.node.as_deref(), Some("node-1"));
    assert_eq!(running.terminated, None);
    // C58: the `image` field of the status, never `imageID`.
    assert_eq!(
        running.image_id.as_deref(),
        Some("sha256:b116e1f5a0c9d4e2a7b3c8d6e5f40112233445566778899aabbccddeeff00112")
    );
    assert!(!running.deleting);

    // U-E9: a memory kill under the launcher is `OOMKilled`, exit 137,
    // while the pod stays `Running` with the agent.
    let killed = pod_of(&fixture("pod-oomkilled.json"), 7443).unwrap();
    let end = killed.terminated.unwrap();
    assert_eq!((end.code, end.reason.as_str()), (137, "OOMKilled"));
    assert_eq!(end.finished_ms, time_ms("2026-11-03T10:21:40Z").unwrap());
    assert!(killed.agent_running);

    // Not a pod.
    assert!(pod_of(&json!({"kind": "Status"}), 7443).is_none());
    assert!(pod_of(&json!({"metadata": {"name": "x"}}), 7443).is_none());
}

#[test]
fn times_are_read_as_the_api_writes_them() {
    assert_eq!(time_ms("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(time_ms("2000-03-01T00:00:00Z"), Some(951_868_800_000));
    assert_eq!(time_ms("2026-11-03T10:15:02Z"), Some(1_793_700_902_000));
    assert_eq!(
        time_ms("2026-11-03T10:15:02.118431Z"),
        Some(1_793_700_902_118)
    );
    for bad in [
        "",
        "2026-11-03",
        "2026-11-03T10:15:02",
        "2026-13-03T10:15:02Z",
        "x",
    ] {
        assert_eq!(time_ms(bad), None, "{bad}");
    }
}

#[test]
fn a_recorded_apparmor_refusal_names_the_node_and_the_profile() {
    // The kubelet refuses the pod as a whole.
    let pod = pod_of(&fixture("pod-apparmor-kubelet.json"), 7443).unwrap();
    let Some(PodFailure::Runtime(why)) = &pod.failure else {
        panic!("{:?}", pod.failure);
    };
    assert!(why.contains("node-2"), "{why}");
    assert!(why.contains("openseat-content-1"), "{why}");
    assert!(why.contains("is not loaded"), "{why}");
    assert_eq!(
        failure_reason(pod.failure.as_ref().unwrap()),
        Some(reason::RUNTIME_UNAVAILABLE)
    );
    assert_eq!(reason::RUNTIME_UNAVAILABLE, "backend.runtime_unavailable");
    assert!(!reason::counts_as_crash(reason::RUNTIME_UNAVAILABLE));

    // The runtime refuses to make the container.
    let object = fixture("pod-apparmor-runtime.json");
    let pod = pod_of(&object, 7443).unwrap();
    let Some(Waiting::Runtime(why)) = &pod.waiting else {
        panic!("{:?}", pod.waiting);
    };
    assert!(why.contains("node-2"), "{why}");
    assert!(why.contains("openseat-content-1"), "{why}");
    assert_eq!(
        waiting_reason(pod.waiting.as_ref().unwrap()),
        reason::RUNTIME_UNAVAILABLE
    );

    // Or only its events say so.
    let events = events_of(fixture("events-apparmor.json")["items"].as_array().unwrap());
    let mut silent = object.clone();
    silent["status"]
        .as_object_mut()
        .unwrap()
        .remove("initContainerStatuses");
    assert_eq!(pod_of(&silent, 7443).unwrap().waiting, None);
    let Some(Waiting::Runtime(why)) = waiting_of_events(&silent, &events) else {
        panic!("the events say nothing");
    };
    assert!(
        why.contains("node-2") && why.contains("openseat-content-1"),
        "{why}"
    );
}

#[test]
fn why_a_pod_waits_or_was_ended_is_the_reason_of_section_6() {
    // It cannot be placed.
    let pod = pod_of(&fixture("pod-unschedulable.json"), 7443).unwrap();
    let Some(Waiting::Unschedulable(why)) = &pod.waiting else {
        panic!("{:?}", pod.waiting);
    };
    assert!(why.contains("0/1 nodes are available"), "{why}");
    assert_eq!(
        waiting_reason(pod.waiting.as_ref().unwrap()),
        "backend.no_capacity"
    );
    // Its image cannot be pulled (U-E8's reasons and text).
    let pod = pod_of(&fixture("pod-image-pull.json"), 7443).unwrap();
    let Some(Waiting::ImagePull(why)) = &pod.waiting else {
        panic!("{:?}", pod.waiting);
    };
    assert!(
        why.contains("container app") && why.contains("not found"),
        "{why}"
    );
    assert_eq!(
        waiting_reason(pod.waiting.as_ref().unwrap()),
        "backend.image_missing"
    );
    // A sub-path the kubelet cannot prepare (C54), from the events.
    let events = events_of(
        fixture("events-failed-mount.json")["items"]
            .as_array()
            .unwrap(),
    );
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].reason, "Failed", "the latest first");
    assert_eq!(events[0].count, 4);
    let waiting = waiting_of_events(&fixture("pod-admitted.json"), &events).unwrap();
    assert!(matches!(&waiting, Waiting::Volume(m) if m.contains("failed to prepare subPath")));
    assert_eq!(waiting_reason(&waiting), "backend.volume_mismatch");
    // Evicted for the node's sake, and for its own excess.
    let pod = pod_of(&fixture("pod-evicted.json"), 7443).unwrap();
    assert!(matches!(&pod.failure, Some(PodFailure::Evicted(m)) if m.contains("low on resource")));
    assert_eq!(
        failure_reason(pod.failure.as_ref().unwrap()),
        Some("backend.pod_evicted")
    );
    let mut own = fixture("pod-evicted.json");
    own["status"]["message"] =
        json!("Usage of EmptyDir volume \"tmp\" exceeds the limit \"1Gi\". ");
    let pod = pod_of(&own, 7443).unwrap();
    assert!(matches!(&pod.failure, Some(PodFailure::OverOwnLimit(_))));
    assert_eq!(failure_reason(pod.failure.as_ref().unwrap()), None);
    // Ended to free the node, as the condition says.
    let mut drained = fixture("pod-running.json");
    drained["status"]["conditions"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "type": "DisruptionTarget", "status": "True", "reason": "EvictionByEvictionAPI",
            "message": "Eviction API: evicting", "lastTransitionTime": "2026-11-03T10:40:00Z",
        }));
    let pod = pod_of(&drained, 7443).unwrap();
    assert!(
        matches!(&pod.failure, Some(PodFailure::Evicted(m)) if m.contains("EvictionByEvictionAPI"))
    );
    // A pod that only waits for its containers says nothing yet.
    assert_eq!(
        pod_of(&fixture("pod-admitted.json"), 7443).unwrap().waiting,
        None
    );
}

#[test]
fn every_refusal_maps_to_its_code() {
    let cases = fixture("refusals.json");
    let cases = cases.as_array().unwrap();
    let mut seen = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let http = u16::try_from(case["http"].as_u64().unwrap()).unwrap();
        let body = &case["body"];
        let refusal = Refusal::classify(
            http,
            body["reason"].as_str().unwrap(),
            body["message"].as_str().unwrap(),
        );
        assert_eq!(
            format!("{refusal:?}"),
            case["refusal"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(refusal.code(), case["code"].as_str().unwrap(), "{name}");
        seen.push(refusal);
    }
    // Every kind of refusal has a recorded case, and every code is one of
    // §6's.
    for refusal in Refusal::ALL {
        assert!(seen.contains(&refusal), "{refusal:?} has no case");
        assert!(
            [
                reason::FORBIDDEN,
                reason::NO_CAPACITY,
                reason::POD_MUTATED,
                reason::RUNTIME_UNAVAILABLE
            ]
            .contains(&refusal.code()),
            "{refusal:?}"
        );
        assert!(!reason::counts_as_crash(refusal.code()), "{refusal:?}");
    }
    // An API that cannot be reached at all.
    assert_eq!(
        openseat_exec::kubernetes::mapping::api_reason(&ApiError::Transport(
            "connection refused".into()
        )),
        "backend.runtime_unavailable"
    );
}

// ---------------------------------------------------------------------
// The fixtures.

/// Writes the pod fixtures from the builder's pod and what the API server
/// adds to it. Run it after a change of the builder:
/// `cargo test -p openseat-exec --test kubernetes_pod -- --ignored`.
#[test]
#[ignore = "writes the fixtures"]
fn write_the_pod_fixtures() {
    for (name, pod) in kube::pod_fixtures() {
        let path = kube::fixture_path(&name);
        let mut text = serde_json::to_string_pretty(&pod).unwrap();
        text.push('\n');
        std::fs::write(path, text).unwrap();
    }
}

#[test]
fn the_pod_fixtures_are_the_builders_pod_as_the_api_answers_it() {
    for (name, pod) in kube::pod_fixtures() {
        assert_eq!(fixture(&name), pod, "{name}: run write_the_pod_fixtures");
    }
}

#[test]
fn the_names_of_the_parts_are_the_ones_other_pieces_use() {
    // The chart's network rule names the agent's port, and the machine's
    // labels are the builder's.
    assert_eq!(pod::PORT_AGENT, "agent");
    assert_eq!(pod::LABEL_NETWORK, "openseat.io/network");
    assert_eq!(pod::NODE_PROFILE_PREFIX, "apparmor.openseat.io/");
}
