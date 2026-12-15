//! `openseat-hub check` on a backend of the `kubernetes` kind (stage 6,
//! piece 6.1-F): what the command prints and whether it succeeds.
//!
//! What is proven here, and what is not:
//!
//! * The kind itself is made as `check` makes it, against a stand-in for
//!   the cluster's API that answers from a script. The stand-in admits no
//!   pod but on a dry run, so the cases here are the ones that end before
//!   a probe pod runs: a rule that is not in force, an account without
//!   the right to make a pod, no database, no cluster. What the probe
//!   pods show is proven with the kind's own tests
//!   (`kubernetes_protect`, `kubernetes_probe_pods` of `openseat-exec`),
//!   and on a real cluster by `tests/cluster/kubernetes/check-tests.sh`.
//! * How a kind's report is printed and counted is proven with a backend
//!   of the `test` kind that is given a report.

#[path = "../../openseat-exec/tests/support/kube_api.rs"]
mod kube_api;

use kube_api::{Api, Asked, Reply};
use openseat_exec::backend::{KindReport, ReportSection};
use openseat_exec::fake::FakeBackend;
use openseat_exec::kubernetes::ApiConfig;
use openseat_exec::set::KindBackend;
use openseat_types::config::HubConfig;
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NAMESPACE: &str = "openseat-content";

fn config(dir: &Path) -> HubConfig {
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
         namespace = \"{NAMESPACE}\"\nvolume_claim = \"data\"\n\
         agent_image = \"registry.example.com/openseat/agent@sha256:{1}\"\n\
         architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"4GiB\"\n\
         [[images]]\nname = \"py\"\n\
         reference = \"registry.example.com/py@sha256:{2}\"\n",
        dir.display(),
        "0".repeat(64),
        "1".repeat(64)
    ))
    .unwrap()
}

/// The database as a Hub's first start leaves it.
async fn database(config: &HubConfig) -> std::path::PathBuf {
    let path = openseat_hub::config::layout(config).database();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let store = openseat_store::sqlite::SqliteStore::open(&path, 1)
        .await
        .unwrap();
    store.close().await;
    path
}

fn status(code: u16, reason: &str, message: &str) -> Reply {
    Reply::Json(
        code,
        json!({"kind": "Status", "status": "Failure", "reason": reason,
            "message": message, "code": code})
        .to_string(),
    )
}

fn is_dry_run(asked: &Asked) -> bool {
    asked.method == "POST"
        && asked.path().ends_with("/pods")
        && asked.query("dryRun").as_deref() == Some("All")
}

/// A cluster whose admission admits, on a dry run, a pod whose name it
/// was not asked before, and refuses a pod whose name it was: the kind
/// sends the pod that breaks no rule first and then, under the same name,
/// one pod for each rule with that rule broken. A breaking pod that
/// `open` says yes to is admitted too: a rule that was removed. It makes
/// no pod: a create that is no dry run is refused, and no pod is there to
/// get or to delete. The Hub's account has the rights of the chart and no
/// other. `namespace_labels` are the labels of the namespace of the pods
/// where an administrator let the account read them; the chart does not
/// (`None`).
async fn cluster(
    open: impl Fn(&Value) -> bool + Send + Sync + 'static,
    namespace_labels: Option<Value>,
) -> Api {
    let names: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
    Api::plain(move |asked, _| {
        let path = asked.path().to_owned();
        let pods = format!("/api/v1/namespaces/{NAMESPACE}/pods");
        if path == "/version" {
            return Reply::Json(200, json!({"gitVersion": "v1.35.0"}).to_string());
        }
        if is_dry_run(asked) {
            let pod = asked.json();
            let name = pod["metadata"]["name"].as_str().unwrap_or("").to_owned();
            let first = names.lock().unwrap().insert(name);
            return if first || open(&pod) {
                Reply::Json(201, pod.to_string())
            } else {
                status(
                    403,
                    "Forbidden",
                    "ValidatingAdmissionPolicy 'openseat-pods' denied request",
                )
            };
        }
        if path == format!("/api/v1/namespaces/{NAMESPACE}")
            && let Some(namespace_labels) = &namespace_labels
        {
            return Reply::Json(
                200,
                json!({"kind": "Namespace", "metadata": {"name": NAMESPACE,
                    "labels": namespace_labels}})
                .to_string(),
            );
        }
        // One pod by its name: there is none.
        if path.starts_with(&format!("{pods}/")) && path.matches('/').count() == 6 {
            return status(404, "NotFound", "pods not found");
        }
        let given = asked.method == "GET"
            && (path == pods
                || path == format!("/api/v1/namespaces/{NAMESPACE}/events")
                || path
                    == format!(
                        "/apis/networking.k8s.io/v1/namespaces/{NAMESPACE}/networkpolicies"
                    ));
        if given {
            if asked.query("watch").is_some() {
                // A watch that ends at once, as at its time limit.
                return Reply::Lines(Vec::new());
            }
            return Reply::Json(
                200,
                json!({"kind": "List", "metadata": {"resourceVersion": "7"}, "items": []})
                    .to_string(),
            );
        }
        status(403, "Forbidden", "the account may not do this")
    })
    .await
}

fn reached(api: &Api) -> ApiConfig {
    ApiConfig {
        request_timeout: Duration::from_secs(10),
        retry: Duration::from_millis(5),
        retry_max: Duration::from_millis(20),
        ..ApiConfig::plain("127.0.0.1", api.addr.port(), NAMESPACE)
    }
}

fn chart_labels() -> Value {
    json!({
        "kubernetes.io/metadata.name": NAMESPACE,
        "openseat.io/part": "content",
        "pod-security.kubernetes.io/enforce": "restricted",
    })
}

/// Every file under a directory with its length and a digest of its
/// bytes, to hold a tree against itself.
fn tree(dir: &Path) -> Vec<(std::path::PathBuf, usize, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.to_string_lossy().ends_with("-shm") {
                continue;
            } else {
                let bytes = std::fs::read(&path).unwrap_or_default();
                let mut digest = std::collections::hash_map::DefaultHasher::new();
                std::hash::Hash::hash(&bytes, &mut digest);
                out.push((path, bytes.len(), std::hash::Hasher::finish(&digest)));
            }
        }
    }
    out.sort();
    out
}

/// The tree after a check, without the one file a check may write: the
/// probes' marker at the volume's root, which the Hub writes there too
/// before its first probe pod and which is the same for every writer.
/// (`tree` leaves out SQLite's `-shm` file: every reader of a database
/// with a write-ahead log marks its place there, and it holds no data.
/// The database and its log are held byte for byte.)
fn tree_after(dir: &Path, config: &HubConfig) -> Vec<(std::path::PathBuf, usize, u64)> {
    let marker = config.server.data_dir.join(".openseat-check");
    tree(dir)
        .into_iter()
        .filter(|(path, _, _)| *path != marker)
        .collect()
}

/// A rule of the chart that was removed is named by what it forbids, the
/// check fails, no probe pod is made (the answer is known without one),
/// the rights of the account and the namespace's labels are examined all
/// the same, and nothing is stored: the database and the keys directory
/// are as before, byte for byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_rule_is_named_and_the_check_fails_and_stores_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    database(&config).await;
    let before = tree(dir.path());

    let api = cluster(
        |pod| pod["spec"]["shareProcessNamespace"] == json!(true),
        Some(chart_labels()),
    )
    .await;
    let (text, ok) = openseat_hub::check::report_with_cluster(&config, reached(&api)).await;

    assert!(!ok, "{text}");
    assert!(!text.contains("NOT EXAMINED"), "{text}");
    assert!(text.contains("backend `k8s` (Kubernetes)"), "{text}");
    // The rule, by what it forbids, as a problem of the kind's section.
    let problem = text
        .lines()
        .find(|l| l.contains("PROBLEM") && l.contains("the content namespace is not constrained"))
        .unwrap_or_else(|| panic!("no problem names the rule: {text}"));
    assert!(
        problem.contains("not in force: `shareProcessNamespace` is not set)"),
        "{problem}"
    );
    // Both protections that rest on the rules are missing, not pending.
    for protection in ["fs_isolation", "distinct_identity"] {
        let line = text
            .lines()
            .find(|l| {
                l.trim_start()
                    .starts_with(&format!("{protection}: instances"))
            })
            .unwrap_or_else(|| panic!("{text}"));
        assert!(
            line.contains(&format!("{protection}: instances MISSING")),
            "{line}"
        );
    }
    // What would provide them is said for a cluster, not for a host.
    assert!(
        text.contains("provided by the chart's admission rules"),
        "{text}"
    );
    assert!(!text.contains("`systemd` backend"), "{text}");
    // The rule on ephemeral containers is shown as not probed (C61).
    assert!(
        text.lines()
            .any(|l| l.contains("not probed: ") && l.contains("ephemeral")),
        "{text}"
    );
    // The NFS preconditions are not verified, each time (C54).
    assert!(text.contains("not verified"), "{text}");
    // The rights: the three the chart gives are there, and none it does
    // not give.
    assert!(text.contains("backend `k8s`: the Hub's account"), "{text}");
    assert!(
        !text
            .lines()
            .any(|l| l.contains("PROBLEM") && l.contains("secrets")),
        "{text}"
    );
    // The namespace carries no label that makes an injector act.
    assert!(
        !text
            .lines()
            .any(|l| l.contains("PROBLEM") && l.contains("inject")),
        "{text}"
    );
    // The preview is named with the cells that are owed (C64).
    assert!(text.contains("preview"), "{text}");

    // No probe pod was asked for: with a rule not in force the answer is
    // known without one. The one pod `check` asked for in earnest is the
    // check pod of the configured image; everything else that is no read
    // was a dry run, or the delete of a pod of its own.
    for asked in api.asked() {
        if asked.method == "GET" || asked.query("dryRun").as_deref() == Some("All") {
            continue;
        }
        let image_pod = asked.method == "POST"
            && asked.path().ends_with("/pods")
            && String::from_utf8_lossy(&asked.body).contains("registry.example.com/py@sha256:");
        let own_delete = asked.method == "DELETE" && asked.path().contains("/pods/");
        assert!(image_pod || own_delete, "{} {}", asked.method, asked.target);
    }
    // Nothing stored.
    assert_eq!(
        tree_after(dir.path(), &config),
        before,
        "check wrote under its directories"
    );
    assert!(
        !config
            .server
            .keys_dir
            .join("agent-authorities.json")
            .exists()
    );
}

/// With every rule in force the probe pods come next. Here the account
/// may not make a pod: the check says that the protections were not
/// probed, fails, and still stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn where_no_probe_pod_can_be_made_the_check_says_so_and_fails() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    database(&config).await;
    let before = tree(dir.path());

    let api = cluster(|_| false, None).await;
    let (text, ok) = openseat_hub::check::report_with_cluster(&config, reached(&api)).await;

    assert!(!ok, "{text}");
    assert!(!text.contains("NOT EXAMINED"), "{text}");
    // With the chart's rights the namespace's labels cannot be read: that
    // is said as not probed, and is no problem.
    let unread = text
        .lines()
        .find(|l| l.contains("has no right to read its namespace"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(unread.contains("not probed: "), "{unread}");
    assert!(!unread.contains("PROBLEM"), "{unread}");
    // Every rule was refused on its dry run, and that is counted.
    assert!(
        text.contains("the Hub, with dry runs and probe pods, attempted"),
        "{text}"
    );
    assert!(
        !text
            .lines()
            .any(|l| l.contains("PROBLEM") && l.contains("not in force")),
        "{text}"
    );
    // A pod was asked for in earnest, and refused.
    assert!(
        api.asked().iter().any(|a| a.method == "POST"
            && a.path().ends_with("/pods")
            && a.query("dryRun").is_none()),
        "no pod was asked for"
    );
    // No protection is claimed.
    assert!(text.contains("fs_isolation: instances"), "{text}");
    assert!(!text.contains("fs_isolation: instances present"), "{text}");
    assert_eq!(
        tree_after(dir.path(), &config),
        before,
        "check wrote under its directories"
    );
}

/// A namespace labelled for a sidecar injector is a problem that names
/// the label (C45).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_namespace_labelled_for_injection_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    database(&config).await;
    let mut labels = chart_labels();
    labels["istio-injection"] = json!("enabled");
    let api = cluster(
        |pod| pod["spec"]["shareProcessNamespace"] == json!(true),
        Some(labels),
    )
    .await;
    let (text, ok) = openseat_hub::check::report_with_cluster(&config, reached(&api)).await;
    assert!(!ok, "{text}");
    assert!(
        text.lines()
            .any(|l| l.contains("PROBLEM") && l.contains("istio-injection")),
        "{text}"
    );
}

/// Before the Hub's first start there is no installation's id for the
/// probe pods to carry: the entry is not examined, the check says why and
/// counts it, and it makes no database.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_database_the_entry_is_not_examined_and_none_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let api = cluster(|_| false, None).await;
    let (text, ok) = openseat_hub::check::report_with_cluster(&config, reached(&api)).await;
    assert!(!ok, "{text}");
    assert!(
        text.contains("backend `k8s` (Kubernetes): NOT EXAMINED"),
        "{text}"
    );
    assert!(text.contains("there is no database at"), "{text}");
    assert!(!openseat_hub::config::layout(&config).database().exists());
    // The cluster was asked nothing.
    assert!(api.asked().is_empty(), "{:?}", api.asked());
}

fn attempt(name: &str, outcome: ProbeOutcome) -> ProbeCheck {
    ProbeCheck {
        name: name.to_owned(),
        protection: openseat_types::config::Protection::FsIsolation,
        scope: ProbeScope::Instances,
        outcome,
        detail: "said by the test".to_owned(),
    }
}

fn test_config(dir: &Path) -> HubConfig {
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"default\"\nkind = \"test\"\ndefault = true\n",
        dir.display()
    ))
    .unwrap()
}

async fn said_of(report: KindReport, attempts: Vec<ProbeCheck>) -> (String, bool) {
    let dir = tempfile::tempdir().unwrap();
    let config = test_config(dir.path());
    let fake = FakeBackend::new();
    fake.set_check_report(report, Some(attempts));
    let given: Vec<(String, Arc<dyn KindBackend>)> = vec![("default".to_owned(), Arc::new(fake))];
    openseat_hub::check::report_with_backends(&config, given).await
}

/// What a kind says of its own is printed under the backend's name; each
/// of its problems counts as one, as a problem of any other kind does,
/// and decides the command's success; what was not probed and a warning
/// count nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kinds_report_is_printed_and_its_problems_decide_the_exit() {
    let mut calm = ReportSection::new("the admission rules");
    calm.shown("11 rules were refused on a dry run");
    calm.not_probed("the rule on ephemeral containers");
    calm.warning("a control run is the administrator's");
    let quiet = KindReport {
        sections: vec![calm.clone()],
        attempts_made_by: "the Hub, with dry runs and probe pods,".to_owned(),
        ..KindReport::default()
    };
    let attempts = vec![
        attempt("admission-host-network", ProbeOutcome::Refused),
        attempt("admission-privileged", ProbeOutcome::Refused),
    ];
    let (text, ok) = said_of(quiet, attempts.clone()).await;
    assert!(
        text.contains(
            "backend `default`: the admission rules\n\
             \x20 11 rules were refused on a dry run\n\
             \x20 not probed: the rule on ephemeral containers\n\
             \x20 warning: a control run is the administrator's\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "probed now: the Hub, with dry runs and probe pods, attempted 2 forbidden \
             actions; 2 were refused"
        ),
        "{text}"
    );
    let base = text.matches("PROBLEM").count();

    let mut loud = calm;
    loud.problem("the rule \"no host network\" is not in force");
    let (text, loud_ok) = said_of(
        KindReport {
            sections: vec![loud],
            attempts_made_by: "the Hub, with dry runs and probe pods,".to_owned(),
            ..KindReport::default()
        },
        attempts,
    )
    .await;
    assert!(
        text.contains("  PROBLEM: the rule \"no host network\" is not in force\n"),
        "{text}"
    );
    assert_eq!(text.matches("PROBLEM").count(), base + 1, "{text}");
    assert!(!loud_ok, "{text}");
    // The one problem is the whole difference: without it the check of
    // this configuration passes, or fails for what it fails without the
    // kind's report too.
    let (plain, plain_ok) = said_of(KindReport::default(), Vec::new()).await;
    assert_eq!(ok, plain_ok, "{plain}");
}

/// A case the cluster cannot be asked is told by the kind as not probed;
/// `check` does not count it once more as an attempt that was not made.
/// An attempt that was not made and that the kind does not set aside
/// still makes the check incomplete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_kind_sets_aside_is_not_counted_as_not_attempted() {
    let attempts = vec![
        attempt("admission-host-network", ProbeOutcome::Refused),
        attempt("admission-runtime-class", ProbeOutcome::NotAttempted),
    ];
    let (text, _) = said_of(
        KindReport {
            set_aside: vec!["admission-runtime-class".to_owned()],
            ..KindReport::default()
        },
        attempts.clone(),
    )
    .await;
    assert!(!text.contains("NOT ATTEMPTED"), "{text}");
    assert!(text.contains("attempted 1 forbidden actions"), "{text}");

    let (text, ok) = said_of(KindReport::default(), attempts).await;
    assert!(text.contains("1 more were NOT ATTEMPTED"), "{text}");
    assert!(!ok, "{text}");
}
