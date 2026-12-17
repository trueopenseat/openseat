//! The pod of a plan, the comparison of C28 and the mapping of the
//! cluster's answers (stage 6, piece 6.1-C), on fixtures written in the
//! shape a Kubernetes 1.37 cluster answers in.
//!
//! No fixture here was read from a cluster. The pod fixtures are the
//! builder's own pod (`pod-planned.json`, as it is sent) and that pod
//! with a model of what the API server adds: the defaulted fields Step 0
//! recorded (U-E6), and statuses whose reasons and texts Step 0 recorded
//! where it saw them (U-E8, U-E9). They are written by
//! `write_the_pod_fixtures`, an ignored test, so that a change of the
//! builder shows as a change of the files. What a cluster itself answered
//! is in `fixtures/kubernetes/recorded/`, when it has been put there
//! (`the_pod_a_cluster_admitted_is_the_pod_that_was_sent`).

#[path = "support/kube.rs"]
mod kube;

use kube::{fixture, plan, settings};
use openseat_exec::kubernetes::compare::{ANNOTATION_LIMIT_RANGER, differences};
use openseat_exec::kubernetes::mapping::{
    events_of, failure_reason, pod_of, states_uid, time_ms, uid_shown_unused, waiting_of_events,
    waiting_reason,
};
use openseat_exec::kubernetes::pod::{self, Mount, PodKind, Settings, build};
use openseat_exec::kubernetes::{ApiError, Refusal};
use openseat_exec::remote::cluster::{PodFailure, PodList, Waiting};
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
            "not a directory a service pod mounts",
        ),
        // Nothing of the volume in the place of the agent's programs, of
        // the launcher or of what holds them.
        (
            vec![log(), Mount::space_data("7", Path::new("/usr/local/bin"))],
            "the directory of the agent's programs",
        ),
        (
            vec![log(), Mount::space_data("7", Path::new("/usr/local/bin/x"))],
            "the directory of the agent's programs",
        ),
        (
            vec![log(), Mount::space_data("7", Path::new("/usr"))],
            "the directory of the agent's programs",
        ),
        (
            vec![log(), Mount::space_data("7", Path::new("/run"))],
            "the shared directory",
        ),
    ] {
        let got = refused(mounts, PodKind::Service);
        assert!(got.contains(why), "{got} (wanted: {why})");
    }
}

#[test]
fn a_pod_of_each_kind_has_only_the_directories_of_section_5() {
    use PodKind::{Build, Check, Maintenance, Run, Service};
    use pod::Dir;
    // §5's table, "Mounted by", and its one exception, the maintenance
    // pod (C40, C30).
    let table: [(Dir, &[PodKind]); 9] = [
        (Dir::Bundle, &[Service, Run]),
        (Dir::Environment, &[Service, Run, Build, Check, Maintenance]),
        (Dir::EnvironmentBuild, &[Build, Maintenance]),
        (Dir::SpaceData, &[Service, Run, Maintenance]),
        (Dir::InstanceLog, &[Service, Run, Build, Check, Maintenance]),
        (Dir::BuildLog, &[Build]),
        (Dir::RunLog, &[Run]),
        (Dir::RunWork, &[Run, Maintenance]),
        (Dir::RunOutput, &[Run, Maintenance]),
    ];
    let mounts = every_mount();
    assert_eq!(mounts.len(), table.len());
    for (dir, kinds) in table {
        let mount = mounts.iter().find(|m| m.dir() == dir).unwrap();
        for kind in PodKind::ALL {
            assert_eq!(
                dir.mounted_by(kind),
                kinds.contains(&kind),
                "{dir:?} {kind:?}"
            );
            // The builder holds to it: the one mount in a pod of the kind.
            let mut p = plan(kind);
            let mut content = (*p.content.take().unwrap()).clone();
            content.mounts = vec![mount.clone()];
            p.content = Some(Arc::new(content));
            p.log_dir = mount.path().to_path_buf();
            let built = build(&settings(), &p);
            if kinds.contains(&kind) {
                assert!(built.is_ok(), "{dir:?} in a {kind:?} pod: {built:?}");
            } else {
                let why = built.unwrap_err().0;
                assert!(
                    why.contains(&format!("not a directory a {} pod mounts", kind.label())),
                    "{dir:?} in a {kind:?} pod: {why}"
                );
            }
        }
    }
    // The cases the review named.
    let d = Path::new("/var/lib/openseat/x");
    for (kind, mount) in [
        (Build, Mount::space_data("7", d)),
        (Build, Mount::bundle("7", "b-12", d)),
        (Service, Mount::run_work("r-9", d)),
        (Service, Mount::run_output("r-9", d)),
        (Build, Mount::run_work("r-9", d)),
        (Check, Mount::space_data("7", d)),
    ] {
        let mut p = plan(kind);
        let mut content = (*p.content.take().unwrap()).clone();
        content.mounts.push(mount);
        p.content = Some(Arc::new(content));
        assert!(build(&settings(), &p).is_err(), "{kind:?}");
    }
}

#[test]
fn the_agent_listens_on_every_address_of_the_pod() {
    // `0.0.0.0` is the agent's word for both families: it binds the IPv6
    // wildcard first (the agent's own tests show it), so one argument
    // serves an IPv4, a dual-stack and an IPv6-only cluster.
    assert_eq!(pod::LISTEN_EVERY_ADDRESS, "0.0.0.0");
    let built = build(&settings(), &plan(PodKind::Service)).unwrap();
    let args = built["spec"]["containers"][0]["args"].as_array().unwrap();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--listen" && w[1] == "0.0.0.0:7443"),
        "{args:?}"
    );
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

/// [6.2-B, C22] The pod of an instance or a run given a Hub socket: it is
/// `hub.sock` in the shared directory, which both containers mount; no
/// other pod has one, any other name is refused, and nothing of it is in
/// the agent's arguments (the agent binds it when the environment asks).
#[test]
fn only_an_instances_or_a_runs_pod_has_a_hub_socket_and_never_in_its_arguments() {
    let s = settings();
    let agent_args = |pod: &Value| -> Vec<String> {
        pod["spec"]["containers"][0]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_owned())
            .collect()
    };
    // The agent binds it when the environment asks (L3): an agent of an
    // earlier release, which knows no such argument, runs the same pod.
    for kind in [PodKind::Service, PodKind::Run] {
        let mut given = plan(kind);
        given.hub_socket = Some("/run/openseat/hub.sock".into());
        let pod = build(&s, &given).unwrap_or_else(|e| panic!("{kind:?}: {}", e.0));
        let args = agent_args(&pod);
        assert!(
            !args.iter().any(|a| a.contains("hub")),
            "{kind:?}: {args:?}"
        );
        for container in ["agent", "app"] {
            assert!(
                mounts_of(&pod, container)
                    .iter()
                    .any(|m| m["name"] == "shared" && m["mountPath"] == "/run/openseat"),
                "{kind:?}: {container} mounts the shared directory"
            );
        }
    }
    for kind in [PodKind::Build, PodKind::Check, PodKind::Maintenance] {
        let mut other = plan(kind);
        other.hub_socket = Some("/run/openseat/hub.sock".into());
        assert!(
            build(&s, &other)
                .unwrap_err()
                .0
                .contains("only the pod of an instance or a run"),
            "{kind:?}"
        );
    }
    for wrong in [
        "/elsewhere/hub.sock",
        "/run/openseat/deeper/hub.sock",
        "/run/openseat",
        "/run/openseat/app.sock",
        "/run/openseat/agent.sock",
        "/run/openseat/other.sock",
    ] {
        let mut bad = plan(PodKind::Service);
        bad.hub_socket = Some(wrong.into());
        assert!(
            build(&s, &bad).unwrap_err().0.contains("Hub socket"),
            "{wrong}"
        );
    }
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
    // A label or an annotation under `openseat.io/` is the Hub's: one
    // that the plan does not have is a difference, whoever added it.
    assert_eq!(
        change(&|p| p["metadata"]["labels"]["openseat.io/kind"] = json!("maintenance")),
        ["metadata.labels.openseat.io/kind"]
    );
    assert_eq!(
        change(&|p| p["metadata"]["labels"]["openseat.io/added"] = json!("x")),
        ["metadata.labels.openseat.io/added"]
    );
    assert_eq!(
        change(&|p| p["metadata"]["labels"]["apparmor.openseat.io/added"] = json!("x")),
        ["metadata.labels.apparmor.openseat.io/added"]
    );
    assert_eq!(
        change(&|p| p["metadata"]["annotations"]["openseat.io/added"] = json!("x")),
        ["metadata.annotations.openseat.io/added"]
    );
    // What a RuntimeClass with `overhead` and `scheduling` adds (the
    // class is not supported): each is a difference, and the overhead's
    // says what it is.
    let planned_plain = build(&settings(), &plan(PodKind::Service)).unwrap();
    let mut classed = fixture("pod-admitted.json");
    classed["spec"]["overhead"] = json!({"cpu": "250m", "memory": "120Mi"});
    classed["spec"]["nodeSelector"]["example.com/sandbox"] = json!("true");
    classed["spec"]["tolerations"]
        .as_array_mut()
        .unwrap()
        .push(json!({"key": "example.com/sandbox", "operator": "Exists", "effect": "NoSchedule"}));
    let found = differences(&planned_plain, &classed);
    let named: Vec<&str> = found.iter().map(|d| d.field.as_str()).collect();
    assert_eq!(
        named,
        [
            "spec.nodeSelector.example.com/sandbox",
            "spec.overhead",
            "spec.tolerations"
        ]
    );
    let text = found[1].to_string();
    assert!(
        text.contains("spec.overhead")
            && text.contains("RuntimeClass")
            && text.contains("overhead"),
        "{text}"
    );
    assert!(!found[0].to_string().contains("RuntimeClass"));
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
fn the_agents_authority_arguments_are_compared_like_every_other() {
    // A pod is compared with the object that was sent for it, which has
    // the authorities of its creation. A plan made again without them is
    // not that object: the admitted pod's authority arguments are then a
    // difference, and nothing is left out to hide it.
    let mut again = plan(PodKind::Service);
    again.authorities.clear();
    let without = build(&settings(), &again).unwrap();
    let admitted = fixture("pod-admitted.json");
    assert_eq!(fields(&without, &admitted), ["spec.containers[agent].args"]);
    let planned = build(&settings(), &plan(PodKind::Service)).unwrap();
    assert_eq!(differences(&planned, &admitted), vec![]);
    // Every other argument is compared.
    let mut other = admitted.clone();
    let args = other["spec"]["containers"][0]["args"]
        .as_array_mut()
        .unwrap();
    let nonce = args.iter().position(|a| a == "--nonce").unwrap();
    args[nonce + 1] = json!("ffffffffffffffffffffffffffffffff");
    assert_eq!(fields(&planned, &other), ["spec.containers[agent].args"]);
    // Another authority in the pod is a difference.
    let full = planned.clone();
    let mut swapped = admitted.clone();
    let args = swapped["spec"]["containers"][0]["args"]
        .as_array_mut()
        .unwrap();
    let at = args.iter().position(|a| a == "--authority").unwrap();
    args[at + 1] =
        json!("-----BEGIN CERTIFICATE-----\nsomeone else's\n-----END CERTIFICATE-----\n");
    assert_eq!(fields(&full, &swapped), ["spec.containers[agent].args"]);
}

/// From the review of 6.4-C: the one-time value is in the agent's
/// arguments, and a difference's text goes to the row's reason and to the
/// log. No difference shows it, whether the arguments differ, the value
/// was changed, or the whole container is gone or another.
#[test]
fn no_difference_shows_the_one_time_value() {
    let planned = build(&settings(), &plan(PodKind::Service)).unwrap();
    let value = plan(PodKind::Service).nonce;
    let admitted = fixture("pod-admitted.json");
    let changed = "ffffffffffffffffffffffffffffffff";
    let mut cases = Vec::new();
    let mut added = admitted.clone();
    added["spec"]["containers"][0]["args"]
        .as_array_mut()
        .unwrap()
        .push(json!("--debug"));
    cases.push(added);
    let mut other_value = admitted.clone();
    let args = other_value["spec"]["containers"][0]["args"]
        .as_array_mut()
        .unwrap();
    let at = args.iter().position(|a| a == "--nonce").unwrap();
    args[at + 1] = json!(changed);
    args.insert(at + 2, json!(format!("--nonce={changed}")));
    cases.push(other_value);
    let mut gone = admitted.clone();
    gone["spec"]["containers"].as_array_mut().unwrap().remove(0);
    cases.push(gone);
    let mut renamed = admitted.clone();
    renamed["spec"]["containers"][0]["name"] = json!("agent-2");
    cases.push(renamed);
    for (n, case) in cases.iter().enumerate() {
        let found = differences(&planned, case);
        assert!(!found.is_empty(), "{n}");
        for d in &found {
            let text = d.to_string();
            assert!(
                !text.contains(&value) && !text.contains(changed),
                "{n}: {text}"
            );
        }
    }
}

#[test]
fn arguments_added_to_another_container_are_a_difference() {
    // The application's container has no arguments in the plan: any that
    // the admitted pod has there are a difference, also when they are
    // spelt as the agent's authority argument is.
    let planned = build(&settings(), &plan(PodKind::Service)).unwrap();
    let mut admitted = fixture("pod-admitted.json");
    assert_eq!(admitted["spec"]["containers"][1]["name"], "app");
    admitted["spec"]["containers"][1]["args"] = json!(["--authority", "x"]);
    assert_eq!(fields(&planned, &admitted), ["spec.containers[app].args"]);
    // The same in the first container.
    let mut first = fixture("pod-admitted.json");
    first["spec"]["initContainers"][0]["args"] = json!(["--authority", "x"]);
    assert_eq!(
        fields(&planned, &first),
        ["spec.initContainers[launcher].args"]
    );
}

// ---------------------------------------------------------------------
// The mapping (§6).

#[test]
fn the_modelled_pods_read_as_the_machine_needs_them() {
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
    assert_eq!(running.address, Some("198.51.100.17:7443".parse().unwrap()));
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
fn an_apparmor_refusal_names_the_node_and_the_profile() {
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
fn an_image_whose_name_holds_the_word_apparmor_and_cannot_be_pulled_is_an_image_that_is_missing() {
    let image = "registry.example.com/openseat/apparmor-tools@sha256:9f2e4d6c8b0a1f3e5d7c9b1a3f5e7d9c0b2a4f6e8d0c2b4a6f8e0d2c4b6a8f0e";
    let pulling = format!(
        "Back-off pulling image \"{image}\": ErrImagePull: rpc error: code = NotFound desc = failed to pull and unpack image \"{image}\": failed to resolve reference \"{image}\": {image}: not found"
    );
    // In the pod's own status, under each of the waiting reasons.
    for why in ["ImagePullBackOff", "ErrImagePull"] {
        let mut pod = fixture("pod-image-pull.json");
        pod["status"]["containerStatuses"][1]["state"]["waiting"] =
            json!({"reason": why, "message": pulling});
        let read = pod_of(&pod, 7443).unwrap();
        assert!(
            matches!(&read.waiting, Some(Waiting::ImagePull(m)) if m.contains("apparmor-tools")),
            "{why}: {:?}",
            read.waiting
        );
        assert_eq!(read.failure, None);
        assert_eq!(
            waiting_reason(read.waiting.as_ref().unwrap()),
            reason::IMAGE_MISSING
        );
    }
    // And in its events, as the kubelet words them (U-E8).
    let silent = fixture("pod-admitted.json");
    for (event_reason, message) in [
        (
            "Failed",
            format!(
                "Failed to pull image \"{image}\": rpc error: code = NotFound desc = failed to pull and unpack image \"{image}\": {image}: not found"
            ),
        ),
        ("Failed", "Error: ErrImagePull".to_owned()),
        ("Failed", "Error: ImagePullBackOff".to_owned()),
        ("BackOff", format!("Back-off pulling image \"{image}\"")),
        ("ErrImagePull", pulling.clone()),
        (
            "InspectFailed",
            format!("Failed to inspect image \"{image}\": rpc error"),
        ),
    ] {
        let events = events_of(&[json!({
            "type": "Warning", "reason": event_reason, "message": message,
            "count": 1, "lastTimestamp": "2026-11-03T10:20:24Z",
        })]);
        let waiting = waiting_of_events(&silent, &events);
        assert!(
            matches!(&waiting, Some(Waiting::ImagePull(_))),
            "{event_reason}: {message}: {waiting:?}"
        );
    }
    // The runtime's and the kubelet's own phrases are still what they
    // are, also for a pod whose image has the word in its name.
    for message in [
        "Error: failed to generate container \"5d0c9a1e4b7f\" spec: failed to generate apparmor spec opts: apparmor profile not found openseat-content-1",
        "Error: failed to create containerd task: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: unable to apply apparmor profile: apparmor failed to apply profile: write /proc/self/attr/apparmor/exec: no such file or directory",
        "Cannot enforce AppArmor: profile \"openseat-content-1\" is not loaded",
    ] {
        let events = events_of(&[json!({
            "type": "Warning", "reason": "Failed", "message": message,
            "count": 1, "lastTimestamp": "2026-11-03T10:20:24Z",
        })]);
        let waiting = waiting_of_events(&silent, &events);
        assert!(
            matches!(&waiting, Some(Waiting::Runtime(_))),
            "{message}: {waiting:?}"
        );
    }
    // A failed pod whose message only names such an image is not an
    // AppArmor refusal.
    let mut failed = fixture("pod-apparmor-kubelet.json");
    failed["status"]["reason"] = json!("DeadlineExceeded");
    failed["status"]["message"] = json!(format!(
        "Pod was active on the node longer than the specified deadline ({image})"
    ));
    let read = pod_of(&failed, 7443).unwrap();
    assert!(
        matches!(&read.failure, Some(PodFailure::Other(_))),
        "{:?}",
        read.failure
    );
}

#[test]
fn an_eviction_for_the_nodes_sake_is_not_the_pods_own_excess() {
    // The kubelet's text for memory pressure, in the form that names what
    // the container used beyond its request: the node's case all the
    // same.
    for message in [
        "The node was low on resource: memory. Threshold quantity: 100Mi, available: 81360Ki. Container app was using 610Mi, request is 512Mi, has larger consumption of memory. ",
        "The node was low on resource: memory. Container app was using 610Mi, which exceeds its request of 512Mi. ",
        "The node was low on resource: ephemeral-storage. Container app was using 2Gi, which exceeds its request of 1Gi. ",
        "The node had condition: [DiskPressure]. ",
    ] {
        let mut pod = fixture("pod-evicted.json");
        pod["status"]["message"] = json!(message);
        let read = pod_of(&pod, 7443).unwrap();
        assert!(
            matches!(&read.failure, Some(PodFailure::Evicted(_))),
            "{message}: {:?}",
            read.failure
        );
        assert_eq!(
            failure_reason(read.failure.as_ref().unwrap()),
            Some(reason::POD_EVICTED)
        );
    }
    // The pod's own excess over a limit.
    for message in [
        "Usage of EmptyDir volume \"tmp\" exceeds the limit \"1Gi\". ",
        "Container app exceeded its local ephemeral storage limit \"1Gi\". ",
        "Pod ephemeral local storage usage exceeds the total limit of containers 1088Mi. ",
    ] {
        let mut pod = fixture("pod-evicted.json");
        pod["status"]["message"] = json!(message);
        let read = pod_of(&pod, 7443).unwrap();
        assert!(
            matches!(&read.failure, Some(PodFailure::OverOwnLimit(_))),
            "{message}: {:?}",
            read.failure
        );
    }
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
    // Every kind of refusal has a written case, and every code is one of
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

/// Writes the pod fixtures: the builder's pod as it is sent, and that pod
/// with the model of what the API server adds to it. Nothing is asked of
/// a cluster. Run it after a change of the builder:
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
fn the_pod_fixtures_are_the_builders_pod_and_the_model_of_the_apis_answer() {
    for (name, pod) in kube::pod_fixtures() {
        assert_eq!(fixture(&name), pod, "{name}: run write_the_pod_fixtures");
    }
    // The planned pod is exactly what is sent: nothing of the API
    // server's is in the file.
    let planned = fixture(kube::PLANNED);
    assert_eq!(
        planned,
        build(&settings(), &plan(PodKind::Service)).unwrap()
    );
    assert!(planned.get("status").is_none());
    for server in [
        "uid",
        "resourceVersion",
        "creationTimestamp",
        "managedFields",
    ] {
        assert!(planned["metadata"].get(server).is_none(), "{server}");
    }
}

/// What a real cluster answered, when it has been put beside the
/// fixtures.
///
/// How the two files are made: `tests/cluster/kubernetes/chart-tests.sh`,
/// run against a cluster with `OPENSEAT_TEST_RECORD_DIR` set, takes
/// `pod-planned.json`, puts the test installation's names in it (the
/// namespace, the images and so on; the script says which), sends it as
/// the Hub's service account with a server-side dry run, and writes into
/// that directory `pod-planned-recorded.json` (the object as it was sent)
/// and `pod-admitted-recorded.json` (the API server's answer). The two
/// are then copied into `tests/fixtures/kubernetes/recorded/`. Nothing in
/// this repository writes them otherwise, and nobody writes them by hand.
///
/// Until they are there this test has nothing to compare: it passes and
/// says so on stderr.
#[test]
fn the_pod_a_cluster_admitted_is_the_pod_that_was_sent() {
    let planned = kube::recorded_path("pod-planned-recorded.json");
    let admitted = kube::recorded_path("pod-admitted-recorded.json");
    if !planned.is_file() || !admitted.is_file() {
        eprintln!(
            "NOT RUN: no answer of a real cluster is recorded ({} and {} are not both there); \
             nothing was compared",
            planned.display(),
            admitted.display()
        );
        return;
    }
    let read = |path: &Path| -> Value {
        let text =
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    };
    let (planned, admitted) = (read(&planned), read(&admitted));
    // The planned twin is the builder's pod but for the installation's
    // names: the same fields are set, to values of the same type.
    fn shape(value: &Value) -> Value {
        match value {
            Value::Object(m) => {
                Value::Object(m.iter().map(|(k, v)| (k.clone(), shape(v))).collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(shape).collect()),
            Value::String(_) => json!("string"),
            Value::Number(_) => json!(0),
            other => other.clone(),
        }
    }
    let mut ours = fixture(kube::PLANNED);
    let mut theirs = planned.clone();
    // The one key that holds a name: the node label of the profile.
    for pod in [&mut ours, &mut theirs] {
        if let Some(selector) = pod["spec"]["nodeSelector"].as_object_mut() {
            let keys: Vec<String> = selector
                .keys()
                .filter(|k| k.starts_with(pod::NODE_PROFILE_PREFIX))
                .cloned()
                .collect();
            for key in keys {
                selector.remove(&key);
                selector.insert(pod::NODE_PROFILE_PREFIX.to_owned(), json!("loaded"));
            }
        }
    }
    assert_eq!(
        shape(&theirs),
        shape(&ours),
        "the recorded planned pod is not the builder's pod: record it again"
    );
    // The answer is a real one: it has what only an API server gives.
    assert!(
        admitted["metadata"]["uid"].is_string(),
        "the answer has no UID"
    );
    assert!(admitted["metadata"]["creationTimestamp"].is_string());
    let found = differences(&planned, &admitted);
    assert!(
        found.is_empty(),
        "the cluster's answer differs from what was sent:\n{}",
        found
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
    // The pod that was really created and read back, if it was recorded:
    // the same comparison holds for a `get`.
    let pending = kube::recorded_path("pod-pending-recorded.json");
    if pending.is_file() {
        let pending = read(&pending);
        let found = differences(&planned, &pending);
        assert!(
            found.is_empty(),
            "the pod read back differs from what was sent:\n{}",
            found
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(pod_of(&pending, 7443).is_some());
    } else {
        eprintln!("NOT RUN: {} is not there", pending.display());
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

/// C18: a pod that does not state its user id at the level of the pod is
/// read with the id 0, which is not the id it runs as: a list that holds
/// one shows no user id unused, as a list that is cut shows none.
#[test]
fn a_pod_that_states_no_user_id_shows_no_user_id_unused() {
    let object = fixture("pod-running.json");
    let stated = pod_of(&object, 7443).unwrap();
    let uid = stated.shape.uid;
    assert!(uid != 0 && states_uid(&stated));
    let mut silent = object.clone();
    silent["metadata"]["name"] = json!("another");
    silent["spec"]["securityContext"]
        .as_object_mut()
        .unwrap()
        .remove("runAsUser");
    // Its containers say it instead, which the reading does not follow.
    silent["spec"]["containers"][0]["securityContext"]["runAsUser"] = json!(uid + 1);
    let silent = pod_of(&silent, 7443).unwrap();
    assert_eq!(silent.shape.uid, 0);
    assert!(!states_uid(&silent));
    let list = |pods: Vec<_>, complete| PodList { pods, complete };
    let whole = list(vec![stated.clone()], true);
    assert_eq!(uid_shown_unused(&whole, uid), Ok(false));
    assert_eq!(uid_shown_unused(&whole, uid + 1), Ok(true));
    assert_eq!(uid_shown_unused(&list(Vec::new(), true), uid), Ok(true));
    assert!(uid_shown_unused(&list(Vec::new(), false), uid).is_err());
    let with_silent = list(vec![stated, silent], true);
    for asked in [uid, uid + 1, uid + 2] {
        let why = uid_shown_unused(&with_silent, asked).unwrap_err();
        assert!(why.contains("does not state its user id"), "{why}");
    }
}

/// What a cluster answered (`recorded/container-status-images-recorded.json`):
/// the status of a pod that names its image by digest carries the image's
/// id only while the node holds no tag of that image. With a tag beside
/// the digest, the field is the tag, and the kind, which takes nothing but
/// an id (C58), does not examine the image: `build-images.sh --import-k3s`
/// therefore leaves no tag on the node.
#[test]
fn a_status_names_an_image_by_its_id_only_while_the_node_holds_no_tag_of_it() {
    use openseat_exec::kubernetes::probes::{image_field, is_image_id};
    let text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/kubernetes/recorded/container-status-images-recorded.json"),
    )
    .unwrap();
    let recorded: serde_json::Value = serde_json::from_str(&text).unwrap();
    for container in ["agent", "app"] {
        let with_tag = image_field(&recorded["held_by_digest_and_by_a_tag"], container).unwrap();
        assert!(!is_image_id(&with_tag), "{with_tag}");
        assert!(
            with_tag.starts_with("localhost/") && !with_tag.contains('@'),
            "{with_tag}"
        );
        let alone = image_field(&recorded["held_by_digest_alone"], container).unwrap();
        assert!(is_image_id(&alone), "{alone}");
        // Neither form is the digest the pod named.
        let named = recorded["held_by_digest_alone"]["spec_images"][container]
            .as_str()
            .unwrap();
        assert!(!named.ends_with(alone.trim_start_matches("sha256:")));
    }
}

/// What a cluster answered, by how the node came to hold the image
/// (`recorded/container-status-image-cases-recorded.json`, C58): `image`
/// is the image's config digest whenever the node holds no tag of it, and
/// the tag whenever it holds one. No id is derived from a tag itself. At a
/// start, a tag is the examined image when `imageID` names a digest the
/// image was examined by (the listed reference's, or the index's its check
/// pod saw), and refused, with the tag named, when it does not; a running
/// pod whose spec is as sent is kept whatever tag the node came to hold
/// since, with a warning.
#[test]
fn what_a_node_reports_for_an_image_by_how_it_came_to_hold_it() {
    use openseat_exec::kubernetes::probes::image_field;
    use openseat_exec::remote::cluster::{Expected, ImageSeen, digest_of, named_otherwise};
    let text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/kubernetes/recorded/container-status-image-cases-recorded.json"),
    )
    .unwrap();
    let recorded: serde_json::Value = serde_json::from_str(&text).unwrap();
    let cases = recorded["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 7);
    // A started pod as the kind reads it, with the case's two fields.
    let started = |image: &str, image_id: &str| {
        let mut running = fixture("pod-running.json");
        let app = running["status"]["containerStatuses"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|s| s["name"] == "app")
            .unwrap();
        app["image"] = json!(image);
        app["imageID"] = json!(image_id);
        pod_of(&running, 7443).unwrap()
    };
    let (mut ids, mut tags) = (0, 0);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let field = image_field(case, "c").unwrap();
        let config = case["config_digest"].as_str().unwrap();
        let spec_image = case["spec_image"].as_str().unwrap();
        let image_id = case["status"]["containerStatuses"][0]["imageID"]
            .as_str()
            .unwrap();
        // `imageID` is never the config digest: no id is taken from it.
        assert!(
            !image_id.ends_with(config.trim_start_matches("sha256:")),
            "{name}"
        );
        let pod = started(&field, image_id);
        assert_eq!(pod.image_digest_ref.as_deref(), Some(image_id), "{name}");
        // The image as listed (by the pod's reference) and examined.
        let examined = Expected {
            image_id: Some(config.to_owned()),
            image_digests: digest_of(spec_image)
                .map(str::to_owned)
                .into_iter()
                .collect(),
            ..Expected::default()
        };
        match case["image_is"].as_str().unwrap() {
            "id" => {
                ids += 1;
                assert_eq!(field, config, "{name}");
                assert_eq!(named_otherwise(&field), None, "{name}");
                assert_eq!(examined.image_at_start(&pod), ImageSeen::Same, "{name}");
                assert_eq!(examined.image_running(&pod), ImageSeen::Same, "{name}");
            }
            "tag" => {
                tags += 1;
                let why = named_otherwise(&field).unwrap();
                assert!(why.contains("names the image by a tag"), "{name}: {why}");
                assert!(why.contains(&format!("images rm {field}")), "{name}: {why}");
                assert!(
                    why.contains("list it in `[[images]]` by its digest")
                        && why.contains("import it into a node untagged"),
                    "{name}: {why}"
                );
                assert!(!why.contains("not supported"), "{name}: {why}");
                // A pod whose spec is as sent, on a node that holds a tag
                // of its image: kept, with the warning.
                let ImageSeen::ByTag(warning) = examined.image_running(&pod) else {
                    panic!("{name}: a running pod is kept");
                };
                assert!(
                    warning.contains("names the image by a tag")
                        && warning.contains("still runs the image sent by digest")
                        && warning.contains(&field),
                    "{name}: {warning}"
                );
                // At a start: the examined image by the digest it is
                // listed by, which `imageID` names, or refused with the
                // tag as the cause where nothing names it (a listing by
                // a tag, which the kind refuses anyway).
                match digest_of(spec_image) {
                    Some(listed) => {
                        assert_eq!(digest_of(image_id), Some(listed), "{name}");
                        assert!(
                            matches!(examined.image_at_start(&pod), ImageSeen::ByTag(_)),
                            "{name}"
                        );
                    }
                    None => {
                        let ImageSeen::Changed(changed) = examined.image_at_start(&pod) else {
                            panic!("{name}: nothing names the examined image");
                        };
                        assert!(
                            changed.contains("names the image by a tag")
                                && changed.contains("names none of the digests"),
                            "{name}: {changed}"
                        );
                    }
                }
            }
            other => panic!("{name}: {other}"),
        }
    }
    assert_eq!((ids, tags), (4, 3));
    // An image listed by its platform digest, which the node pulled by its
    // index first: `imageID` names the index. The index is one of the
    // image's digests only once its check pod's `imageID` named it beside
    // the id; a tag the node holds then is the examined image at a start.
    let after = cases
        .iter()
        .find(|c| c["name"] == "pulled_by_a_platform_digest_after_its_index")
        .unwrap();
    let image_id = after["status"]["containerStatuses"][0]["imageID"]
        .as_str()
        .unwrap();
    let listed = digest_of(after["spec_image"].as_str().unwrap()).unwrap();
    assert_ne!(digest_of(image_id), Some(listed));
    let pod = started("docker.io/library/alpine:3.22", image_id);
    let mut examined = Expected {
        image_id: Some(after["config_digest"].as_str().unwrap().to_owned()),
        image_digests: vec![listed.to_owned()],
        ..Expected::default()
    };
    assert!(
        matches!(examined.image_at_start(&pod), ImageSeen::Changed(_)),
        "{:?}",
        examined.image_at_start(&pod)
    );
    examined
        .image_digests
        .push(digest_of(image_id).unwrap().to_owned());
    assert!(matches!(examined.image_at_start(&pod), ImageSeen::ByTag(_)));
    // The pod as the kind reads it: a started application whose status
    // carries a tag has no id, and the tag is kept to say why; one that
    // has not started carries the reference the pod named, which is
    // neither.
    let mut running = fixture("pod-running.json");
    let app = running["status"]["containerStatuses"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|s| s["name"] == "app")
        .unwrap();
    app["image"] = json!("docker.io/library/busybox:1.35.0");
    let pod = pod_of(&running, 7443).unwrap();
    assert_eq!(pod.image_id, None);
    assert_eq!(
        pod.image_tag.as_deref(),
        Some("docker.io/library/busybox:1.35.0")
    );
    let mut waiting = running.clone();
    let app = waiting["status"]["containerStatuses"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|s| s["name"] == "app")
        .unwrap();
    app["state"] = json!({"waiting": {"reason": "ContainerCreating"}});
    let pod = pod_of(&waiting, 7443).unwrap();
    assert_eq!((pod.image_id, pod.image_tag), (None, None));
    assert_eq!(
        pod_of(&fixture("pod-running.json"), 7443)
            .unwrap()
            .image_tag,
        None
    );
    // What is neither an id nor a tag is still a runtime's own form.
    let odd = named_otherwise("registry.example.com/a@sha256:00").unwrap();
    assert!(odd.contains("not supported"), "{odd}");
}

/// `packaging/kubernetes/build-images.sh --import-k3s` leaves each image
/// on the node under its digest alone (review of 6.1-H): run against
/// stand-ins of `podman`, `sudo` and the cluster's `ctr`, which records
/// every call it is given, the calls are exactly the import, the name by
/// digest and its checks, and the removal of the tag.
#[test]
fn build_images_imports_into_k3s_and_removes_the_tag() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let script = root.join("packaging/kubernetes/build-images.sh");
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => {
            eprintln!("skipped: the script builds for amd64 and arm64 only, not {other}");
            return;
        }
    };
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let names = dir.path().join("names");
    let calls = dir.path().join("calls");
    std::fs::write(&names, "").unwrap();
    std::fs::write(&calls, "").unwrap();
    let digest = format!("sha256:{}", "cd".repeat(32));
    let put = |name: &str, text: String| {
        let path = bin.join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    put(
        "podman",
        format!(
            r#"#!/bin/bash
case "$1 $2" in
"image inspect")
    case "$4" in
    *Architecture*) echo {arch} ;;
    *) echo "sha256:{id}" ;;
    esac ;;
"save --format") : >"$5" ;;
build*) ;;
*) exit 2 ;;
esac
exit 0
"#,
            id = "ef".repeat(32),
        ),
    );
    put("sudo", "#!/bin/bash\nexec \"$@\"\n".into());
    put(
        "ctr",
        format!(
            r#"#!/bin/bash
names={names}
echo "$*" >>{calls}
[ "$1" = --namespace ] && shift 2
[ "$1" = images ] || exit 2
case "$2" in
import) echo "localhost/openseat-agent:t1" >>"$names" ;;
ls)
    if [ "$3" = --quiet ]; then grep -xF "${{4#name==}}" "$names"
    else echo "REF TYPE DIGEST SIZE"; grep -qxF "${{3#name==}}" "$names" && echo "${{3#name==}} type {digest} 1"
    fi ;;
tag) [ "$3" = --force ] && shift; grep -qxF "$3" "$names" && echo "$4" >>"$names" ;;
rm) grep -vxF "$3" "$names" >"$names.new"; mv "$names.new" "$names" ;;
*) exit 2 ;;
esac
exit 0
"#,
            names = names.display(),
            calls = calls.display(),
        ),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let done = std::process::Command::new("bash")
        .arg(&script)
        .args(["--only", "agent", "--tag", "t1", "--import-k3s"])
        .current_dir(&root)
        .env("PATH", &path)
        .env("OPENSEAT_CONTAINER_TOOL", "podman")
        .env("OPENSEAT_K3S_CTR", bin.join("ctr"))
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&done.stdout);
    assert!(
        done.status.success(),
        "{out}{}",
        String::from_utf8_lossy(&done.stderr)
    );
    let by_digest = format!("localhost/openseat-agent@{digest}");
    assert_eq!(
        out.lines().last(),
        Some(format!("agent, in k3s: {by_digest}").as_str())
    );
    let ns = "--namespace k8s.io images";
    let recorded = std::fs::read_to_string(&calls).unwrap();
    let mut recorded: Vec<String> = recorded.lines().map(str::to_owned).collect();
    // The archive is a temporary file of the script's.
    let first = recorded.first().cloned().unwrap_or_default();
    assert!(
        first.starts_with(&format!("{ns} import /")) && first.ends_with("/image.tar"),
        "{first}"
    );
    recorded[0] = format!("{ns} import <archive>");
    assert_eq!(
        recorded,
        [
            format!("{ns} import <archive>"),
            format!("{ns} ls name==localhost/openseat-agent:t1"),
            format!("{ns} tag --force localhost/openseat-agent:t1 {by_digest}"),
            format!("{ns} ls --quiet name=={by_digest}"),
            format!("{ns} ls name=={by_digest}"),
            format!("{ns} rm localhost/openseat-agent:t1"),
            format!("{ns} ls --quiet name=={by_digest}"),
        ]
    );
    // The node holds the image by its digest alone.
    assert_eq!(std::fs::read_to_string(&names).unwrap().trim(), by_digest);
}

/// `tests/cluster/kubernetes/import-image.sh` leaves the image on the
/// node under its digest alone: the tag an import needs is removed again,
/// since a node that holds a tag of an image names the image by it (the
/// recorded cases above). The script runs here against stand-ins of
/// `podman`, `sudo` and the cluster's `ctr` that keep the names the
/// node's containerd would hold in a file.
#[test]
fn the_import_script_leaves_the_image_under_its_digest_alone() {
    use std::os::unix::fs::PermissionsExt;
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/cluster/kubernetes/import-image.sh");
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let names = dir.path().join("names");
    std::fs::write(&names, "").unwrap();
    let digest = format!("sha256:{}", "ab".repeat(32));
    let put = |name: &str, text: String| {
        let path = bin.join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    put(
        "podman",
        "#!/bin/bash\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && : >\"$2\"; shift; done\n"
            .into(),
    );
    put("sudo", "#!/bin/bash\nexec \"$@\"\n".into());
    put(
        "ctr",
        format!(
            r#"#!/bin/bash
names={names}
[ "$1" = --namespace ] && shift 2
[ "$1" = images ] || exit 2
case "$2" in
import) echo "docker.io/library/app:import" >>"$names" ;;
ls)
    if [ "$3" = --quiet ]; then grep -xF "${{4#name==}}" "$names"
    else echo "REF TYPE DIGEST SIZE"; grep -qxF "${{3#name==}}" "$names" && echo "${{3#name==}} type {digest} 1"
    fi ;;
tag) grep -qxF "$4" "$names" && echo "$5" >>"$names" ;;
rm) grep -vxF "$3" "$names" >"$names.new"; mv "$names.new" "$names" ;;
*) exit 2 ;;
esac
exit 0
"#,
            names = names.display(),
        ),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run = |name: &str| {
        std::process::Command::new("bash")
            .arg(&script)
            .args(["Containerfile", ".", name])
            .env("PATH", &path)
            .env("OPENSEAT_K3S_CTR", bin.join("ctr"))
            .output()
            .unwrap()
    };
    let done = run("docker.io/library/app");
    let out = String::from_utf8_lossy(&done.stdout);
    assert!(
        done.status.success(),
        "{out}{}",
        String::from_utf8_lossy(&done.stderr)
    );
    let reference = format!("docker.io/library/app@{digest}");
    assert_eq!(out.lines().last(), Some(reference.as_str()));
    // The node holds the digest's name and no tag.
    assert_eq!(std::fs::read_to_string(&names).unwrap().trim(), reference);
    // A name with a tag or a digest is refused before anything is built.
    for name in ["docker.io/library/app:1", reference.as_str()] {
        assert!(!run(name).status.success(), "{name}");
    }
}

#[test]
fn only_a_run_pod_with_a_backstop_has_an_active_deadline() {
    let service = build(&settings(), &plan(PodKind::Service)).unwrap();
    assert!(service["spec"].get("activeDeadlineSeconds").is_none());
    let mut run = plan(PodKind::Run);
    let none = build(&settings(), &run).unwrap();
    assert!(none["spec"].get("activeDeadlineSeconds").is_none());
    let mut content = (**run.content.as_ref().unwrap()).clone();
    content.active_deadline_seconds = Some(3_720);
    run.content = Some(Arc::new(content.clone()));
    let pod = build(&settings(), &run).unwrap();
    assert_eq!(pod["spec"]["activeDeadlineSeconds"], 3_720);
    // A cluster refuses zero: the field must be positive.
    content.active_deadline_seconds = Some(0);
    run.content = Some(Arc::new(content));
    let pod = build(&settings(), &run).unwrap();
    assert_eq!(pod["spec"]["activeDeadlineSeconds"], 1);
}
