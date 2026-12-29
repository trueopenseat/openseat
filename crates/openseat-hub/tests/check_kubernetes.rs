//! `openseat-hub check` on a backend of the `kubernetes` kind (stage 6,
//! piece 6.1-F): what the command prints and whether it succeeds.
//!
//! What is proven here, and what is not:
//!
//! * The kind itself is made as `check` makes it, against a stand-in for
//!   the cluster's API that answers from a script. The stand-in admits no
//!   pod but on a dry run, so the cases over it are the ones that end
//!   before a probe pod runs: a rule that is not in force, an account
//!   without the right to make a pod, no database, no cluster.
//! * Where probe pods run, the kind is examined through a scripted world
//!   in the place of the cluster's facts and its probe pods
//!   (`support/scripted.rs` of `openseat-exec`, which answers each probe
//!   as a pod's launcher was seen to answer it): a sound cluster, on
//!   which `check` says "ready" and succeeds; one fault at a time; the
//!   API lost part way; a record of the Hub that `check` does not take.
//!   The pods of that world are no pods: what a real probe pod leaves on
//!   the volume and in the cluster is shown by `kubernetes_probe_pods` of
//!   `openseat-exec` and, on a real cluster, by
//!   `tests/cluster/kubernetes/check-tests.sh`.
//! * How a kind's report is printed and counted is proven with a backend
//!   of the `test` kind that is given a report.

#[path = "../../openseat-exec/tests/support/kube.rs"]
mod kube;
#[path = "../../openseat-exec/tests/support/kube_api.rs"]
mod kube_api;
#[path = "../../openseat-exec/tests/support/scripted.rs"]
mod scripted;

use kube_api::{Api, Asked, Hole, Reply};
use openseat_exec::backend::{
    BoxFuture, Capabilities, Established, KindReport, LastEstablished, ReportSection,
};
use openseat_exec::fake::FakeBackend;
use openseat_exec::kinds::Examine;
use openseat_exec::kubernetes::ApiConfig;
use openseat_exec::kubernetes::protect::{DryRun, Examiner, Facts, NamespaceSeen, RightSeen};
use openseat_exec::kubernetes::uids::UidClaims;
use openseat_exec::set::KindBackend;
use openseat_types::config::HubConfig;
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope};
use scripted::{Scripted, Shown, World};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NAMESPACE: &str = "openseat-content";

/// A directory of a test, not under `/tmp`: the probe pods mount their own
/// `/tmp`, and a data directory beneath it cannot be planned into them, so
/// the check would end before what the test is about.
///
/// The first place that is writable: the temporary directory unless it is
/// `/tmp`, the target directory's, `/var/tmp`. Never the worktree: a killed
/// run would leave files in it.
fn scratch() -> tempfile::TempDir {
    [
        std::env::temp_dir(),
        std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")),
        std::path::PathBuf::from("/var/tmp"),
    ]
    .into_iter()
    .filter(|base| !base.starts_with("/tmp"))
    .find_map(|base| tempfile::tempdir_in(base).ok())
    .expect("a writable directory outside /tmp")
}

/// Runs the test `name` in a process of its own, for a test that takes
/// `hub.lock` as a command does: the gate of that lock is the whole
/// process's (`openseat_types::fence::install`), and with it shut or lost
/// every other test of this program that runs at that moment is refused its
/// writes, or opens it again for this one. `false` in that process: the
/// test goes on there.
fn ran_in_a_process_of_its_own(name: &str) -> bool {
    const ALONE: &str = "OPENSEAT_TEST_IN_ITS_OWN_PROCESS";
    if std::env::var_os(ALONE).is_some() {
        return false;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{said}");
    assert!(said.contains("1 passed"), "the test did not run: {said}");
    true
}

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
/// where the account may read them, as the chart lets it; `None` is the
/// chart of an earlier release, which did not.
async fn cluster(
    open: impl Fn(&Value) -> bool + Send + Sync + 'static,
    namespace_labels: Option<Value>,
) -> Api {
    Api::plain(chart_script(open, namespace_labels)).await
}

/// What [`cluster`] answers, for a stand-in of another kind.
fn chart_script(
    open: impl Fn(&Value) -> bool + Send + Sync + 'static,
    namespace_labels: Option<Value>,
) -> impl Fn(&Asked, usize) -> Reply + Send + Sync + 'static {
    let names: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
    move |asked, _| {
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
        if path == "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews"
            && asked.method == "POST"
        {
            // The chart's role, as `rbac.yaml` has it; the right to read
            // the namespace where the test says the account has it.
            let mut review = asked.json();
            let a = review["spec"]["resourceAttributes"].clone();
            let of = |key: &str| a[key].as_str().unwrap_or("").to_owned();
            let verb = of("verb");
            let allowed = of("namespace") == NAMESPACE
                && of("subresource").is_empty()
                && match (of("group").as_str(), of("resource").as_str()) {
                    ("", "pods") => {
                        ["create", "get", "list", "watch", "delete"].contains(&verb.as_str())
                    }
                    ("", "events") => verb == "list",
                    ("networking.k8s.io", "networkpolicies") => {
                        ["get", "list"].contains(&verb.as_str())
                    }
                    ("", "namespaces") => {
                        verb == "get" && of("name") == NAMESPACE && namespace_labels.is_some()
                    }
                    _ => false,
                };
            review["status"] = json!({"allowed": allowed});
            return Reply::Json(201, review.to_string());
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
        // One pod by its name: there is none, as the API says it: its own
        // Status about that pod (a bare 404 is no answer about a pod).
        if path.starts_with(&format!("{pods}/")) && path.matches('/').count() == 6 {
            let name = path.rsplit('/').next().unwrap_or_default();
            return Reply::Json(
                404,
                json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                    "reason": "NotFound", "message": format!("pods \"{name}\" not found"),
                    "details": {"name": name, "kind": "pods"}, "code": 404})
                .to_string(),
            );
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
    }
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
    let dir = scratch();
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
    for precondition in [
        "not probed: NFS precondition, not verified: a firewall on each node",
        "not probed: NFS precondition, not verified: the chart's cluster-wide admission rule",
    ] {
        assert!(text.contains(precondition), "{text}");
    }
    // The rights: those the chart gives are there, and none it does not
    // give; each was asked by a review of the account's own access.
    assert!(text.contains("backend `k8s`: the Hub's account"), "{text}");
    let allowed = text
        .lines()
        .find(|l| l.contains("allowed, as they must be (9): "))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        allowed.contains("get namespaces `openseat-content`"),
        "{allowed}"
    );
    let refused = text
        .lines()
        .find(|l| l.contains("refused, as they must be ("))
        .unwrap_or_else(|| panic!("{text}"));
    for what in [
        "get secrets in the content namespace",
        "create pods/exec in the content namespace",
        "get nodes in the whole cluster",
    ] {
        assert!(refused.contains(what), "{what}: {refused}");
    }
    assert!(
        !text.lines().any(|l| l.contains("PROBLEM")
            && (l.contains("a right the chart does not give")
                || l.contains("refused a right it needs")
                || l.contains("nothing is known of it"))),
        "{text}"
    );
    // `check` probes this kind each time, and says so.
    assert!(text.contains("backend `k8s`: probed now"), "{text}");
    // A start of content would be refused, and that is a problem in the
    // words of the refusal.
    assert!(
        text.lines().any(|l| l.contains("PROBLEM")
            && l.contains("every start of content on this backend is refused now")
            && l.contains("the content namespace is not constrained")),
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
        // A review of the account's own access makes nothing.
        if asked.path() == "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews" {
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

// ---------------------------------------------------------------------
// `check` from outside the cluster (stage 6, §10.1, piece 6.4-B; C84).

/// The account the chart's content-only install makes for a Hub outside,
/// as the content namespace names it.
const HUB_ACCOUNT: &str = "system:serviceaccount:openseat:openseat-hub";

/// How the stand-in for a cluster seen from outside answers.
#[derive(Clone)]
struct Outside {
    /// Who the token is for, as a `SelfSubjectReview` answers.
    account: &'static str,
    /// How far the API's clock is ahead of the Hub's, in seconds.
    clock: i64,
    /// Whether the account is allowed everything it asks.
    admin: bool,
    /// What the content namespace's `openseat.io/hub-account` names.
    annotated: &'static str,
    /// Whether the entry names the cluster's name service (`name_service`).
    name_service: bool,
    /// The epoch floor the ConfigMap holds, when the stand-in has the
    /// fence at the API (6.4-J): its policy refuses a pod with an epoch
    /// below it, or with none, and the account may patch pods and read
    /// and patch the one ConfigMap.
    floor: Option<i64>,
}

impl Default for Outside {
    fn default() -> Outside {
        Outside {
            account: HUB_ACCOUNT,
            clock: 0,
            admin: false,
            annotated: HUB_ACCOUNT,
            name_service: true,
            floor: None,
        }
    }
}

/// The ConfigMap the entries of these tests name as the floor's.
const FLOOR_MAP: &str = "openseat-epoch-floor";

/// What the chart's policy answers on a dry run: a pod with no epoch is
/// refused in its own words, one below the floor in the floor's, and any
/// other is the other rules' to judge (`None`). The words are the API's own
/// report of a denial by `<release>-epoch-fence`.
fn fenced_pod(pod: &Value, floor: i64) -> Option<Reply> {
    let epoch = pod
        .pointer("/metadata/annotations/openseat.io~1epoch")
        .and_then(Value::as_str)
        .and_then(|e| e.parse::<i64>().ok());
    let said = match epoch {
        None => "the pod carries no valid openseat epoch annotation".to_owned(),
        Some(e) if e < floor => format!(
            "the pod's epoch is below the openseat epoch floor of {FLOOR_MAP}: this Hub is behind"
        ),
        Some(_) => return None,
    };
    Some(status(
        403,
        "Forbidden",
        &format!(
            "pods \"p\" is forbidden: ValidatingAdmissionPolicy 'openseat-epoch-fence' with \
             binding 'openseat-epoch-fence' denied request: {said}"
        ),
    ))
}

/// The cluster of [`cluster`] with every rule in force, over TLS, with
/// what `check` from outside asks beside: the account, the clock in the
/// `Date` of the version's answer, and the content namespace that names
/// the Hub's account.
async fn outside_cluster(outside: Outside) -> (String, Api) {
    let (authority, server) = kube_api::tls_pair();
    let base = chart_script(|_| false, Some(chart_labels()));
    let api = Api::tls(server, move |asked, n| {
        let path = asked.path();
        if path == "/version" {
            let at = std::time::SystemTime::now();
            let at = if outside.clock >= 0 {
                at + Duration::from_secs(outside.clock.unsigned_abs())
            } else {
                at - Duration::from_secs(outside.clock.unsigned_abs())
            };
            return Reply::JsonWith(
                200,
                json!({"gitVersion": "v1.37.3"}).to_string(),
                vec![("Date".to_owned(), kube_api::http_date(at))],
            );
        }
        if let Some(floor) = outside.floor {
            let maps = format!("/api/v1/namespaces/{NAMESPACE}/configmaps/{FLOOR_MAP}");
            if path == maps && asked.method == "GET" {
                return Reply::Json(
                    200,
                    json!({"kind": "ConfigMap", "metadata": {"name": FLOOR_MAP},
                        "data": {"floor": floor.to_string()}})
                    .to_string(),
                );
            }
            if path.starts_with("/apis/admissionregistration.k8s.io/v1/") && asked.method == "GET" {
                return Reply::Json(200, json!({"metadata": {"name": "x"}}).to_string());
            }
            if is_dry_run(asked)
                && let Some(refusal) = fenced_pod(&asked.json(), floor)
            {
                return refusal;
            }
            if path == "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews"
                && asked.method == "POST"
            {
                let mut review = asked.json();
                let a = review["spec"]["resourceAttributes"].clone();
                let of = |key: &str| a[key].as_str().unwrap_or("").to_owned();
                let resource = of("resource");
                if of("subresource").is_empty()
                    && ((resource == "pods" && of("verb") == "patch") || resource == "configmaps")
                {
                    let name = if resource == "pods" { "" } else { FLOOR_MAP };
                    review["status"] = json!({"allowed": of("namespace") == NAMESPACE
                        && of("name") == name
                        && ["get", "patch"].contains(&of("verb").as_str())});
                    return Reply::Json(201, review.to_string());
                }
            }
        }
        if path == "/apis/authentication.k8s.io/v1/selfsubjectreviews" {
            return Reply::Json(
                201,
                json!({"apiVersion": "authentication.k8s.io/v1", "kind": "SelfSubjectReview",
                    "status": {"userInfo": {"username": outside.account,
                        "groups": ["system:authenticated"]}}})
                .to_string(),
            );
        }
        if path == "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews" && outside.admin {
            let mut review = asked.json();
            review["status"] = json!({"allowed": true});
            return Reply::Json(201, review.to_string());
        }
        if path == format!("/api/v1/namespaces/{NAMESPACE}") {
            return Reply::Json(
                200,
                json!({"kind": "Namespace", "metadata": {"name": NAMESPACE,
                    "labels": chart_labels(),
                    "annotations": {"openseat.io/hub-account": outside.annotated,
                        "meta.helm.sh/release-namespace": "openseat"}}})
                .to_string(),
            );
        }
        base(asked, n)
    })
    .await;
    (authority, api)
}

/// A token whose claims end `life` from now, as `kubectl create token`
/// makes one; the signature is not judged.
fn token_for(life: Duration) -> String {
    use base64::Engine as _;
    let part = |v: Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
    let end = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        + life;
    format!(
        "{}.{}.c2lnbmF0dXJl",
        part(json!({"alg": "RS256"})),
        part(json!({"sub": HUB_ACCOUNT, "exp": end.as_secs()}))
    )
}

/// The configuration of a Hub outside the cluster of `api`, with its
/// keys: the authority and a token that ends `life` from now.
fn outside_config(
    dir: &Path,
    authority: &str,
    api: &Api,
    life: Duration,
    name_service: bool,
) -> HubConfig {
    use std::os::unix::fs::PermissionsExt;
    let keys = dir.join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    std::fs::write(keys.join("kubernetes-ca.crt"), authority).unwrap();
    let token = keys.join("kubernetes-token");
    std::fs::write(&token, token_for(life)).unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut config = config(dir);
    let entry = config.backends.first_mut().unwrap();
    entry.api_server = Some(format!("https://127.0.0.1:{}", api.addr.port()));
    entry.api_ca_file = Some("kubernetes-ca.crt".into());
    entry.api_token_file = Some("kubernetes-token".into());
    entry.name_service = name_service.then(|| "10.43.0.10".to_owned());
    // The default of a Hub outside is the relay; these tests are of the
    // pods' own addresses unless one sets the relay itself.
    entry.agent_route = Some(openseat_types::config::AgentRoute::Direct);
    config
}

/// The lines of the section `title` of the backend `k8s`.
fn section<'a>(text: &'a str, title: &str) -> Vec<&'a str> {
    let head = format!("backend `k8s`: {title}");
    let mut lines = text.lines().skip_while(|l| !l.starts_with(&head));
    let Some(_) = lines.next() else {
        panic!("no section `{title}`: {text}");
    };
    lines.take_while(|l| l.starts_with("  ")).collect()
}

const OUTSIDE: &str = "the Hub outside the cluster";

/// `check` as the command runs it, on a Hub outside the cluster of the
/// stand-in.
async fn checked_outside(outside: Outside, life: Duration) -> (String, bool, Api) {
    let dir = scratch();
    let name_service = outside.name_service;
    let (authority, api) = outside_cluster(outside).await;
    let config = outside_config(dir.path(), &authority, &api, life, name_service);
    database(&config).await;
    let (text, ok) = openseat_hub::check::report(&config).await;
    (text, ok, api)
}

const MONTH: Duration = Duration::from_secs(30 * 86_400);

/// [6.4-E] `check` from outside names the way to the agents: the direct
/// route in words, and with `agent_route = "relay"` the relay's address,
/// and as problems that it cannot be asked (here nothing listens) and that
/// no probe pod's agent was reached through it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_names_the_way_to_the_agents() {
    let dir = scratch();
    let (authority, api) = outside_cluster(Outside::default()).await;
    let mut config = outside_config(dir.path(), &authority, &api, MONTH, true);
    database(&config).await;
    config.backends.first_mut().unwrap().agent_route =
        Some(openseat_types::config::AgentRoute::Direct);
    let (text, _) = openseat_hub::check::report(&config).await;
    let lines = section(&text, OUTSIDE);
    assert!(
        lines.iter().any(
            |l| l.contains("the direct route (`agent_route = \"direct\"`")
                && l.contains("the relay is the default")
        ),
        "{lines:#?}"
    );
    let entry = config.backends.first_mut().unwrap();
    entry.agent_route = Some(openseat_types::config::AgentRoute::Relay);
    entry.relay_address = Some("127.0.0.1:1".to_owned());
    entry.relay_connect_timeout = Some("2s".parse().unwrap());
    let (text, ok) = openseat_hub::check::report(&config).await;
    assert!(!ok, "{text}");
    let lines = section(&text, OUTSIDE);
    assert!(
        lines.iter().any(|l| l.contains(
            "the relay (`agent_route = \"relay\"`, the default of a Hub outside) at 127.0.0.1:1"
        ) && l.contains("end to end")),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("PROBLEM") && l.contains("the relay could not be asked to open")),
        "{lines:#?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("the direct route")),
        "{lines:#?}"
    );
}

/// [6.4-B] `check` on a Hub outside the cluster (C84) reaches the API by
/// the entry's keys wherever it runs, not as a pod: it examines the
/// backend as inside, and adds who the token is for (the chart's account,
/// by a `SelfSubjectReview`), the token's life, and the clock against the
/// API's `Date`, one second off being within the allowance. The rights
/// are asked with the own-pod right among those that must be refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_names_the_account_the_token_s_life_and_the_clock() {
    let (text, _, api) = checked_outside(
        Outside {
            clock: 1,
            ..Outside::default()
        },
        MONTH,
    )
    .await;
    assert!(!text.contains("NOT EXAMINED"), "{text}");
    assert!(text.contains("backend `k8s` (Kubernetes)"), "{text}");
    let lines = section(&text, OUTSIDE);
    assert!(
        !lines
            .iter()
            .any(|l| l.contains("PROBLEM") || l.contains("warning")),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains(HUB_ACCOUNT) && l.contains("the chart's account")),
        "{lines:#?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("the token ends")),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("the API's clock") && l.contains("within")),
        "{lines:#?}"
    );
    // The rights: the own-pod right is refused, as it must be, and none
    // the chart does not give is allowed.
    let refused = text
        .lines()
        .find(|l| l.contains("refused, as they must be ("))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        refused.contains("get pods `openseat-hub-0` in the Hub's own namespace"),
        "{refused}"
    );
    assert!(
        !text.lines().any(|l| l.contains("PROBLEM")
            && (l.contains("a right the chart does not give")
                || l.contains("nothing is known of it"))),
        "{text}"
    );
    // Every request went over the checked connection with the token.
    let asked = api.asked();
    assert!(
        asked
            .iter()
            .any(|a| a.path() == "/apis/authentication.k8s.io/v1/selfsubjectreviews")
    );
    assert!(
        asked
            .iter()
            .all(|a| a.headers["authorization"].starts_with("Bearer "))
    );
    let own = asked
        .iter()
        .filter(|a| a.path() == "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews")
        .filter(|a| a.json()["spec"]["resourceAttributes"]["namespace"] == "openseat")
        .count();
    assert!(own > 0, "the Hub's own namespace is the account's");
}

/// [6.4-I] `check` on a Hub outside that reaches the API by a kubeconfig
/// (C98) names the context, the server and the credential's kind, and the
/// end of a plug-in's credential; the plug-in runs once for all of the
/// check's requests, and its token is what each carries.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_by_a_kubeconfig_names_the_context_the_server_and_the_credential() {
    use base64::Engine as _;
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch();
    let (authority, api) = outside_cluster(Outside::default()).await;
    let keys = dir.path().join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    let end = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let at = openseat_exec::kubernetes::client::utc_text(i64::try_from(end).unwrap());
    let stamp = format!("{}T{}Z", &at[..10], &at[11..19]);
    let plugin = keys.join("get-token.sh");
    std::fs::write(
        &plugin,
        format!(
            "#!/bin/sh\necho run >> '{runs}'\n\
             echo '{{\"apiVersion\":\"client.authentication.k8s.io/v1\",\"kind\":\"ExecCredential\",\
             \"status\":{{\"token\":\"plugin-token\",\"expirationTimestamp\":\"{stamp}\"}}}}'\n",
            runs = keys.join("runs").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let ca = base64::engine::general_purpose::STANDARD.encode(&authority);
    let server = format!("https://127.0.0.1:{}", api.addr.port());
    let kubeconfig = format!(
        "apiVersion: v1\nkind: Config\nclusters:\n- name: lab\n  cluster:\n    server: {server}\n    \
         certificate-authority-data: {ca}\ncontexts:\n- name: hub-outside\n  context:\n    \
         cluster: lab\n    user: hub\ncurrent-context: hub-outside\nusers:\n- name: hub\n  user:\n    \
         exec:\n      apiVersion: client.authentication.k8s.io/v1\n      command: ./get-token.sh\n      \
         interactiveMode: Never\n"
    );
    let file = keys.join("kubeconfig");
    std::fs::write(&file, kubeconfig).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut config = config(dir.path());
    let entry = config.backends.first_mut().unwrap();
    entry.api_kubeconfig = Some("kubeconfig".into());
    entry.agent_route = Some(openseat_types::config::AgentRoute::Direct);
    database(&config).await;
    let (text, _) = openseat_hub::check::report(&config).await;
    let lines = section(&text, OUTSIDE);
    let line = lines
        .iter()
        .find(|l| l.contains("the context `hub-outside`"))
        .unwrap_or_else(|| panic!("{lines:#?}"));
    assert!(
        line.contains(&server)
            && line.contains("credential plug-in")
            && line.contains("./get-token.sh")
            && line.contains(&at),
        "{line}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains(HUB_ACCOUNT) && l.contains("the chart's account")),
        "{lines:#?}"
    );
    let asked = api.asked();
    assert!(!asked.is_empty());
    assert!(
        asked
            .iter()
            .all(|a| a.headers["authorization"] == "Bearer plugin-token")
    );
    let runs = std::fs::read_to_string(keys.join("runs")).unwrap();
    assert_eq!(runs.lines().count(), 1, "the plug-in ran once");
}

/// [6.4-B] A clock five seconds off either way fails `check`; one second
/// off passes (the case above).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_fails_a_clock_five_seconds_off() {
    for clock in [5, -5] {
        let (text, ok, _) = checked_outside(
            Outside {
                clock,
                ..Outside::default()
            },
            MONTH,
        )
        .await;
        assert!(!ok);
        let lines = section(&text, OUTSIDE);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("PROBLEM") && l.contains("the API's clock")),
            "{clock}: {lines:#?}"
        );
    }
    let (text, _, _) = checked_outside(
        Outside {
            clock: -1,
            ..Outside::default()
        },
        MONTH,
    )
    .await;
    let lines = section(&text, OUTSIDE);
    assert!(!lines.iter().any(|l| l.contains("PROBLEM")), "{lines:#?}");
}

/// [6.4-G] A Hub outside has the host's `resolv.conf`, not the pods': the
/// control of every network attempt connects to the cluster's name service,
/// so `check` says, as a problem, that the entry names none (the first
/// cluster run: three protections stayed pending and every deployment was
/// refused), and shows the address where it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_needs_the_name_service_the_pods_use() {
    let (text, ok, _) = checked_outside(Outside::default(), MONTH).await;
    let lines = section(&text, OUTSIDE);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("`name_service`, 10.43.0.10:53") && !l.contains("PROBLEM")),
        "{lines:#?}"
    );
    assert!(!lines.iter().any(|l| l.contains("PROBLEM")), "{lines:#?}");
    let _ = ok;
    let (text, ok, _) = checked_outside(
        Outside {
            name_service: false,
            ..Outside::default()
        },
        MONTH,
    )
    .await;
    assert!(!ok, "{text}");
    let lines = section(&text, OUTSIDE);
    assert!(
        lines.iter().any(|l| l.contains("PROBLEM")
            && l.contains("no `name_service`")
            && l.contains("`network_policy` and `peer_isolation` stay pending")),
        "{lines:#?}"
    );
}

/// [6.4-B] A token of another account, or of an administrator, fails
/// `check`: another service account is not the chart's, and an
/// administrator's credential is no service account and is allowed what
/// must be refused, the own-pod right among it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_fails_another_account_and_an_administrator() {
    let (text, ok, _) = checked_outside(
        Outside {
            account: "system:serviceaccount:openseat:builder",
            ..Outside::default()
        },
        MONTH,
    )
    .await;
    assert!(!ok);
    let lines = section(&text, OUTSIDE);
    assert!(
        lines.iter().any(|l| l.contains("PROBLEM")
            && l.contains("system:serviceaccount:openseat:builder")
            && l.contains(HUB_ACCOUNT)),
        "{lines:#?}"
    );

    let (text, ok, _) = checked_outside(
        Outside {
            account: "kubernetes-admin",
            admin: true,
            ..Outside::default()
        },
        MONTH,
    )
    .await;
    assert!(!ok);
    let lines = section(&text, OUTSIDE);
    assert!(
        lines.iter().any(|l| l.contains("PROBLEM")
            && l.contains("`kubernetes-admin`")
            && l.contains("not a service account")),
        "{lines:#?}"
    );
    for right in [
        "get secrets in the content namespace",
        "get pods `openseat-hub-0` in the Hub's own namespace",
    ] {
        assert!(
            text.lines().any(|l| l.contains("PROBLEM")
                && l.contains("a right the chart does not give")
                && l.contains(right)),
            "{right}: {text}"
        );
    }
}

/// [6.4-B] Without `api_server` no path of a Hub outside runs (C82): the
/// configuration is not outside, `check` adds no section for it, asks no
/// `SelfSubjectReview` and reads no token's life or clock, and the rights
/// are asked as of a Hub pod; with the cluster out of reach as well, no
/// token file of the keys directory is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_api_server_no_outside_path_runs() {
    let dir = scratch();
    let config = config(dir.path());
    assert!(!config.kubernetes_outside());
    assert!(
        config
            .backends
            .iter()
            .all(|b| b.kubernetes_api(&config.server.keys_dir).is_none())
    );
    database(&config).await;
    let api = cluster(|_| false, Some(chart_labels())).await;
    let (text, _) = openseat_hub::check::report_with_cluster(&config, reached(&api)).await;
    assert!(text.contains("backend `k8s` (Kubernetes)"), "{text}");
    assert!(
        !text.contains(&format!("backend `k8s`: {OUTSIDE}")),
        "{text}"
    );
    for outside in ["SelfSubjectReview", "the token ends", "the API's clock"] {
        assert!(!text.contains(outside), "{outside}: {text}");
    }
    assert!(
        !api.asked()
            .iter()
            .any(|a| a.path() == "/apis/authentication.k8s.io/v1/selfsubjectreviews"),
        "{:?}",
        api.asked()
    );
    // Reached as a pod, where this test is none: no token file is read.
    let (text, _) = openseat_hub::check::report(&config).await;
    assert!(
        !text.contains(&format!("backend `k8s`: {OUTSIDE}")),
        "{text}"
    );
    assert!(!text.contains("token file"), "{text}");
}

/// [6.4-B] An annotation `openseat.io/hub-account` that names no service
/// account is a warning (C84): the own-pod right is then asked of the
/// token's own account, never left unasked in silence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_warns_of_an_annotation_that_names_no_service_account() {
    let (text, _, _) = checked_outside(
        Outside {
            annotated: "kubernetes-admin",
            ..Outside::default()
        },
        MONTH,
    )
    .await;
    let lines = section(&text, OUTSIDE);
    assert!(
        lines.iter().any(|l| l.contains("warning")
            && l.contains("`kubernetes-admin`")
            && l.contains("not a service account")),
        "{lines:#?}"
    );
    let refused = text
        .lines()
        .find(|l| l.contains("refused, as they must be ("))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        refused.contains("get pods `openseat-hub-0` in the Hub's own namespace"),
        "{refused}"
    );
}

/// [6.4-B] The token's life: below seven days a warning, below one day a
/// problem (C83).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_warns_of_a_token_near_its_end() {
    let (text, _, _) = checked_outside(Outside::default(), Duration::from_secs(3 * 86_400)).await;
    let lines = section(&text, OUTSIDE);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("warning") && l.contains("the token ends")),
        "{lines:#?}"
    );
    assert!(!lines.iter().any(|l| l.contains("PROBLEM")), "{lines:#?}");
    let (text, ok, _) = checked_outside(Outside::default(), Duration::from_secs(12 * 3600)).await;
    assert!(!ok);
    let lines = section(&text, OUTSIDE);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("PROBLEM") && l.contains("the token ends")),
        "{lines:#?}"
    );
}

/// [6.4-B] `openseat-hub backend sweep` from outside the cluster reaches
/// it by the entry's keys, as the Hub does: the pods are listed over the
/// checked connection with the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backend_sweep_reaches_the_cluster_from_outside() {
    let dir = scratch();
    let (authority, api) = outside_cluster(Outside::default()).await;
    let config = outside_config(dir.path(), &authority, &api, MONTH, true);
    database(&config).await;
    let said = openseat_hub::remote_sweep::sweep_offline(
        &config,
        "k8s",
        openseat_hub::remote_sweep::Unknown::List,
    )
    .await;
    assert!(said.is_ok(), "{said:?}");
    let asked = api.asked();
    assert!(
        asked.iter().any(
            |a| a.method == "GET" && a.path() == format!("/api/v1/namespaces/{NAMESPACE}/pods")
        ),
        "{asked:?}"
    );
    assert!(
        asked
            .iter()
            .all(|a| a.headers["authorization"].starts_with("Bearer "))
    );
    assert!(
        asked.iter().all(|a| a.method == "GET"),
        "a list deletes nothing"
    );
}

/// [6.4-D, C89] `backend sweep --stop-unknown` and `--leave-unknown` change
/// what the cluster or the installation holds: they take `hub.lock`
/// exclusive, without waiting, and are refused with the holder's words
/// while another Hub holds it. `--list` only reads and takes none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_offline_sweep_that_changes_things_is_refused_while_another_hub_holds_hub_lock() {
    if ran_in_a_process_of_its_own(
        "an_offline_sweep_that_changes_things_is_refused_while_another_hub_holds_hub_lock",
    ) {
        return;
    }
    use openseat_hub::hub_lock::{HubLock, Mode, Scope};
    use openseat_hub::remote_sweep::{Unknown, sweep_offline};
    let dir = scratch();
    let (authority, api) = outside_cluster(Outside::default()).await;
    let config = outside_config(dir.path(), &authority, &api, MONTH, true);
    database(&config).await;
    let layout = openseat_hub::config::layout(&config);
    let held = HubLock::take(
        layout.data_dir(),
        &Scope::Installation,
        Mode::Exclusive,
        "member hub-a",
        Box::new(|_| {}),
    )
    .unwrap();
    for unknown in [Unknown::Stop, Unknown::Leave] {
        let refused = sweep_offline(&config, "k8s", unknown).await.unwrap_err();
        assert!(
            refused.contains("hub.lock is held by another Hub"),
            "{refused}"
        );
        assert!(refused.contains("member hub-a"), "{refused}");
    }
    assert!(
        api.asked().iter().all(|a| a.method == "GET"),
        "nothing was changed: {:?}",
        api.asked()
    );
    // A list takes no lock.
    sweep_offline(&config, "k8s", Unknown::List).await.unwrap();
    drop(held);
    // Once the other Hub is gone the sweep runs, and lets the lock go.
    sweep_offline(&config, "k8s", Unknown::Stop).await.unwrap();
    HubLock::take(
        layout.data_dir(),
        &Scope::Installation,
        Mode::Exclusive,
        "next",
        Box::new(|_| {}),
    )
    .expect("the sweep let go of hub.lock");
}

/// [6.4-D, C89] The offline sweep's client of the cluster carries the
/// gate of `hub.lock`: with the gate shut once the lock is taken, a
/// `--stop-unknown` sends no delete and a `--leave-unknown` writes no word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_offline_sweep_sends_no_delete_while_the_gate_of_hub_lock_is_shut() {
    if ran_in_a_process_of_its_own(
        "an_offline_sweep_sends_no_delete_while_the_gate_of_hub_lock_is_shut",
    ) {
        return;
    }
    use openseat_hub::remote_sweep::{Unknown, allowed_file, sweep_offline_with};
    let dir = scratch();
    let (authority, server) = kube_api::tls_pair();
    let base = chart_script(|_| false, Some(chart_labels()));
    let pod: Value = serde_json::from_str(include_str!(
        "../../openseat-exec/tests/fixtures/kubernetes/pod-running.json"
    ))
    .unwrap();
    let api = Api::tls(server, move |asked, n| {
        if asked.method == "GET"
            && asked.path() == format!("/api/v1/namespaces/{NAMESPACE}/pods")
            && asked.query("watch").is_none()
        {
            return Reply::Json(
                200,
                json!({"kind": "List", "metadata": {"resourceVersion": "7"}, "items": [pod]})
                    .to_string(),
            );
        }
        if asked.method == "DELETE" {
            return Reply::Json(
                200,
                json!({"kind": "Status", "status": "Success"}).to_string(),
            );
        }
        base(asked, n)
    })
    .await;
    let config = outside_config(dir.path(), &authority, &api, MONTH, true);
    database(&config).await;
    let layout = openseat_hub::config::layout(&config);
    for unknown in [Unknown::Stop, Unknown::Leave] {
        let said = sweep_offline_with(&config, "k8s", unknown, |fence| {
            fence.lose("the test shut the gate");
        })
        .await;
        let refused = said.unwrap_err();
        assert!(refused.contains("hub.lock"), "{refused}");
        assert!(
            api.asked().iter().all(|a| a.method != "DELETE"),
            "no delete was sent: {:?}",
            api.asked()
        );
    }
    assert!(
        !allowed_file(&layout, "k8s").exists(),
        "no word was written"
    );
}

/// With every rule in force the probe pods come next. Here the account
/// may not make a pod: the check says that the protections were not
/// probed, fails, and still stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn where_no_probe_pod_can_be_made_the_check_says_so_and_fails() {
    let dir = scratch();
    let config = config(dir.path());
    database(&config).await;
    let before = tree(dir.path());

    let api = cluster(|_| false, None).await;
    let (text, ok) = openseat_hub::check::report_with_cluster(&config, reached(&api)).await;

    assert!(!ok, "{text}");
    assert!(!text.contains("NOT EXAMINED"), "{text}");
    // With the rights of an earlier chart the namespace's labels cannot
    // be read: that is said as not probed, with the command that gives
    // the right, and is no problem.
    let unread = text
        .lines()
        .find(|l| l.contains("has no right to read its namespace"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(unread.contains("not probed: "), "{unread}");
    assert!(!unread.contains("PROBLEM"), "{unread}");
    assert!(
        unread.contains(&format!(
            "kubectl -n {NAMESPACE} create role openseat-read-namespace --verb=get \
             --resource=namespaces --resource-name={NAMESPACE}"
        )),
        "{unread}"
    );
    // That no probe pod answered is a problem, not "not probed".
    assert!(
        text.lines().any(|l| l.contains("PROBLEM")
            && l.contains("no probe pod answered, so no protection was probed")),
        "{text}"
    );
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

/// A directory with stand-ins for the programs `check` runs on the
/// Hub's own machine, kept for as long as the process: a Python that
/// names its version and a `uv`. They are no part of what is examined
/// here, and a machine without them must not decide these tests.
fn programs() -> &'static Path {
    use std::os::unix::fs::PermissionsExt;
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = scratch();
        for (name, says) in [("python3", "3.13.1"), ("uv", "uv 0.9.0")] {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\necho '{says}'\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    })
    .path()
}

/// A configuration with nothing to find beside its `kubernetes` entry.
fn sound_config(dir: &Path, more: &str) -> HubConfig {
    // `survives_hub_restart` is pending for builds on this kind in this
    // release, and the default `require` names it: `check` then counts
    // it, whatever the cluster is like. A sound entry leaves it out.
    let more = if more.contains("require") {
        more.to_owned()
    } else {
        format!("require = [\"fs_isolation\", \"peer_isolation\", \"network_policy\"]\n{more}")
    };
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [tools]\nuv = \"{2}/uv\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"{2}/python3\"\n\
         [[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
         namespace = \"{NAMESPACE}\"\nvolume_claim = \"data\"\n\
         agent_image = \"registry.example.com/openseat/agent@sha256:{1}\"\n\
         architecture = \"amd64\"\napparmor_profile = \"openseat-content-1\"\n\
         max_instances = 5\nmax_memory = \"4GiB\"\n{more}\
         [[images]]\nname = \"py\"\nreference = \"{IMAGE}\"\n\
         python = [{{ version = \"3.12\", path = \"/usr/bin/python3\" }}]\n",
        dir.display(),
        "0".repeat(64),
        programs().display(),
    ))
    .unwrap()
}

const IMAGE: &str = "registry.example.com/py@sha256:1111111111111111111111111111111111111111111111111111111111111111";
/// Two ids that are the same in their first five characters and differ
/// after them.
const IMAGE_ID: &str = "sha256:b116e1f5a0c9d4e2a7b3c8d6e5f40112233445566778899aabbccddeeff00112";

/// A cluster as the chart installs it, with the one image of the
/// configuration in it. Its pods mount the volume as the Hub of `config`
/// mounts its data directory, whatever file system the test runs on.
fn sound_world(config: &HubConfig) -> World {
    let mut world = World::sound();
    let data = openseat_hub::config::layout(config).data_dir().to_owned();
    if let Some(own) = openseat_hub::mounts::of(&data)
        && let Some(mount) = world.mount.as_mut()
        && own.fs_type != "nfs4"
    {
        mount.0 = own.fs_type;
        mount.2 = "rw".to_owned();
    }
    world.images.insert(
        IMAGE.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(json!({"os_release": {"ID": "debian", "VERSION_ID": "13"},
                "tools": [], "interpreters": [{"path": "/usr/bin/python3", "ran": true,
                    "status": 0, "output": "Python 3.12.3"}]})),
            ..Shown::default()
        },
    );
    world
}

fn examined_by(scripted: &Scripted) -> Examine {
    Examine {
        facts: Arc::new(scripted.clone()),
        probes: Arc::new(scripted.clone()),
    }
}

/// `check` on `config`, with the backend examined through `scripted`:
/// the text, whether it succeeded, and the stand-in for the API.
async fn checked(config: &HubConfig, scripted: &Scripted) -> (String, bool, Api) {
    let api = cluster(|_| false, None).await;
    let (text, ok) = openseat_hub::check::report_with_cluster_examined(
        config,
        reached(&api),
        examined_by(scripted),
    )
    .await;
    (text, ok, api)
}

fn problems(text: &str) -> Vec<&str> {
    text.lines().filter(|l| l.contains("PROBLEM")).collect()
}

/// The probe pods of the protections that the scripted world was asked
/// for.
fn probe_pods(scripted: &Scripted) -> usize {
    scripted
        .world()
        .opened
        .iter()
        .filter(|p| {
            ["instances-", "builds-", "runs-"]
                .iter()
                .any(|column| p.name.starts_with(column))
        })
        .count()
}

/// [6.1-F] On a cluster that is wholly sound, `check` on its
/// `kubernetes` entry has no problem, says "ready" and succeeds. The
/// probe pods ran, each as an id of `build_uids` that was claimed for it
/// and given back, and nothing is stored: the tree of the data and keys
/// directories is as before, byte for byte, with no claim left in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sound_kubernetes_entry_is_ready_and_check_succeeds_and_stores_nothing() {
    let dir = scratch();
    let config = sound_config(dir.path(), "");
    database(&config).await;
    let before = tree(dir.path());

    let scripted = Scripted::new(sound_world(&config));
    let (text, ok, api) = checked(&config, &scripted).await;

    assert_eq!(problems(&text), Vec::<&str>::new(), "{text}");
    assert!(ok, "{text}");
    assert!(text.trim_end().ends_with("result: ready"), "{text}");
    assert!(!text.contains("NOT EXAMINED"), "{text}");
    assert!(!text.contains("NOT ATTEMPTED"), "{text}");
    assert!(text.contains("backend `k8s`: probed now"), "{text}");
    assert!(
        text.contains("a start of content is not refused by this kind"),
        "{text}"
    );
    for protection in [
        "fs_isolation",
        "distinct_identity",
        "peer_isolation",
        "network_policy",
    ] {
        assert!(
            text.contains(&format!("{protection}: instances present")),
            "{protection}: {text}"
        );
    }
    // The image is usable, and its id is shown with enough of it to
    // tell it from another (the first twelve characters of the digest).
    assert!(text.contains("usable, id sha256:b116e1f5a0c9,"), "{text}");
    // The probe pods ran: the five of the protections, and the check
    // pod of the image.
    assert_eq!(probe_pods(&scripted), 5, "{text}");
    assert!(scripted.world().opened.len() > 5);
    let uids: BTreeSet<u32> = scripted.world().opened.iter().map(|p| p.uid).collect();
    assert!(
        uids.iter().all(|uid| (170_000..=170_999).contains(uid)),
        "{uids:?}"
    );
    // Through the API, `check` changed nothing: it only read.
    for asked in api.asked() {
        assert_eq!(asked.method, "GET", "{} {}", asked.method, asked.target);
    }
    // Nothing stored, and no claim of a user id left.
    assert_eq!(
        tree_after(dir.path(), &config),
        before,
        "check wrote under its directories"
    );
    assert!(
        !tree(dir.path())
            .iter()
            .any(|(path, _, _)| path.to_string_lossy().contains("uid-")),
        "a claim was left"
    );
    assert!(
        !config
            .server
            .keys_dir
            .join("agent-authorities.json")
            .exists()
    );
}

/// A namespace labelled for a sidecar injector is a problem that names
/// the label (C45), and the only one: everything else of the cluster is
/// sound, so the label alone makes the check fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_namespace_labelled_for_injection_is_named() {
    let dir = scratch();
    let config = sound_config(dir.path(), "");
    database(&config).await;
    let mut world = sound_world(&config);
    world.namespace = Some(json!({"metadata": {"name": NAMESPACE, "labels": {
        "pod-security.kubernetes.io/enforce": "restricted",
        "istio-injection": "enabled",
    }}}));
    let (text, ok, _api) = checked(&config, &Scripted::new(world)).await;
    assert!(!ok, "{text}");
    let problems = problems(&text);
    assert_eq!(problems.len(), 1, "{text}");
    assert!(
        problems[0].contains("labelled for injection: the label `istio-injection: enabled`"),
        "{text}"
    );
    assert!(text.contains("result: 1 problem(s) to fix"), "{text}");
}

/// [C70 (4)] `check` fails wherever a start of content would be
/// refused, in the words of that refusal, whatever `isolation.require`
/// names. A protection the default `require` leaves out
/// (`resource_limits`) whose probe gave no verdict is pending, which
/// stops every start: the check does not say "ready". And with `require
/// = []` and no probe pod that could run, six pending columns do not
/// read as "ready" either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_fails_where_a_start_would_be_refused_whatever_require_names() {
    let dir = scratch();
    let config = sound_config(dir.path(), "");
    database(&config).await;
    let mut world = sound_world(&config);
    world.memory_uncounted = true;
    let (text, ok, _api) = checked(&config, &Scripted::new(world)).await;
    let limits = text
        .lines()
        .find(|l| l.trim_start().starts_with("resource_limits: instances"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(limits.contains("PENDING"), "{limits}");
    assert!(limits.contains("(not required)"), "{limits}");
    assert!(!ok, "{text}");
    let problems_ = problems(&text);
    assert_eq!(problems_.len(), 1, "{text}");
    assert!(
        problems_[0].contains("every start of content on this backend is refused now")
            && problems_[0].contains("`isolation.protection_missing`")
            && problems_[0].contains(
                "the `kubernetes` kind starts no content: its protections are not \
                 established: resource_limits (instances-a-memory:"
            ),
        "{text}"
    );

    let dir = scratch();
    let config = sound_config(dir.path(), "require = []\n");
    database(&config).await;
    let mut world = sound_world(&config);
    world.fault = Some(openseat_exec::kubernetes::probes::ProbeFault::new(
        openseat_exec::remote::machine::reason::NO_CAPACITY,
        "0/1 nodes are available",
    ));
    let (text, ok, _api) = checked(&config, &Scripted::new(world)).await;
    assert!(!ok, "{text}");
    assert!(
        text.lines().any(|l| l.contains("PROBLEM")
            && l.contains("no probe pod answered, so no protection was probed")
            && l.contains("0/1 nodes are available")),
        "{text}"
    );
    assert!(
        text.lines().any(|l| l.contains("PROBLEM")
            && l.contains("every start of content on this backend is refused now")),
        "{text}"
    );
}

/// What a cluster answers until its API is lost: the dry runs after the
/// first `after`, and the namespace's own object, are not answered.
struct Lost {
    inner: Scripted,
    after: usize,
}

impl Facts for Lost {
    fn version(&self) -> BoxFuture<'_, Result<String, String>> {
        self.inner.version()
    }
    fn good_pod(&self, uid: u32) -> Result<Value, String> {
        self.inner.good_pod(uid)
    }
    fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun> {
        Box::pin(async move {
            if self.inner.world().dry_runs >= self.after {
                self.inner.world().dry_runs += 1;
                return DryRun::Unknown("the request timed out".to_owned());
            }
            self.inner.dry_run(pod).await
        })
    }
    fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        self.inner.network_policies()
    }
    fn name_service(&self) -> Option<SocketAddr> {
        self.inner.name_service()
    }
    fn api_server(&self) -> Option<SocketAddr> {
        self.inner.api_server()
    }
    fn reaches(&self, target: SocketAddr) -> BoxFuture<'_, bool> {
        self.inner.reaches(target)
    }
    fn rights(&self) -> BoxFuture<'_, Vec<RightSeen>> {
        self.inner.rights()
    }
    fn namespace(&self) -> BoxFuture<'_, NamespaceSeen> {
        Box::pin(async { NamespaceSeen::Unknown("the request timed out".to_owned()) })
    }
}

/// [C45] The API is lost part way: the protections were probed and are
/// all present, and then the cluster answers neither the dry run of the
/// pod that breaks no rule nor the read of the namespace. Each is a
/// problem, and the check fails: a time-out is not "nothing found".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn where_the_api_is_lost_part_way_the_check_fails() {
    // How many dry runs a whole check makes on this cluster.
    let dir = scratch();
    let config = sound_config(dir.path(), "");
    database(&config).await;
    let whole = Scripted::new(sound_world(&config));
    let (text, ok, _api) = checked(&config, &whole).await;
    assert!(ok, "{text}");
    let dry_runs = whole.world().dry_runs;
    assert!(dry_runs > 20, "{dry_runs}");

    let dir = scratch();
    let config = sound_config(dir.path(), "");
    database(&config).await;
    let before = tree(dir.path());
    let scripted = Scripted::new(sound_world(&config));
    let api = cluster(|_| false, None).await;
    // Lost before the last dry run: the one `check` makes of its own.
    let examine = Examine {
        facts: Arc::new(Lost {
            inner: scripted.clone(),
            after: dry_runs - 1,
        }),
        probes: Arc::new(scripted.clone()),
    };
    let (text, ok) =
        openseat_hub::check::report_with_cluster_examined(&config, reached(&api), examine).await;
    assert!(!ok, "{text}");
    // The protections were probed before the loss.
    assert_eq!(probe_pods(&scripted), 5, "{text}");
    assert!(text.contains("fs_isolation: instances present"), "{text}");
    let problems = problems(&text);
    assert_eq!(problems.len(), 2, "{text}");
    assert!(
        problems.iter().any(
            |l| l.contains("whether admission changes a pod was not probed")
                && l.contains("the request timed out")
        ),
        "{text}"
    );
    assert!(
        problems.iter().any(
            |l| l.contains("the content namespace's labels were not probed")
                && l.contains("the request timed out")
        ),
        "{text}"
    );
    assert!(text.contains("result: 2 problem(s) to fix"), "{text}");
    assert_eq!(
        tree_after(dir.path(), &config),
        before,
        "check wrote under its directories"
    );
}

/// [C46; decided for 6.1-F] `check` always probes a `kubernetes` entry.
/// The Hub's database holds a record of this backend that the kind
/// itself would take in the place of its probe pods (it is settled, and
/// of the same Hub, cluster, entry, images and policies); `check` does
/// not look at it, probes with pods, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_probes_a_kubernetes_entry_whatever_the_hub_recorded() {
    use openseat_store::repo::BackendRepo as _;
    let dir = scratch();
    let config = sound_config(dir.path(), "");
    let path = database(&config).await;
    let scripted = Scripted::new(sound_world(&config));

    // The record, as a Hub on this cluster writes it.
    let layout = openseat_hub::config::layout(&config);
    let entry = &config.backends[0];
    let settings = openseat_exec::kubernetes::kind::settings_of(entry, &layout).unwrap();
    let claims = tempfile::tempdir().unwrap();
    let examiner_of = || {
        Examiner::new(
            Arc::new(scripted.clone()),
            Arc::new(scripted.clone()),
            &settings,
            entry.kubernetes_space_uids(),
            Arc::new(UidClaims::new(
                claims.path().join("claims"),
                entry.kubernetes_build_uids(),
            )),
            config.images.clone(),
        )
    };
    let none = BTreeSet::new();
    let hub = examiner_of();
    hub.images.examine(&none).await;
    hub.protect.establish(&none).await;
    let mut capabilities = Capabilities::uniform("kubernetes", &Established::Tested);
    capabilities.protections = hub.protect.protections();
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: hub.protect.kind_version(),
        capabilities: capabilities.clone(),
    };
    // The kind takes this record in the place of its probe pods.
    let again = examiner_of();
    assert!(
        !again
            .protect
            .establish_needed(Some(last.clone()), &none)
            .await,
        "the record of the test is not one the kind takes"
    );
    let store = openseat_store::sqlite::SqliteStore::open(&path, 2)
        .await
        .unwrap();
    store
        .record_protections(&openseat_store::model::ProtectionCheck {
            backend: "k8s".to_owned(),
            kind: "kubernetes".to_owned(),
            checked_at: 2,
            hub_version: last.hub_version.clone(),
            kind_version: last.kind_version.clone(),
            result: serde_json::to_string(&capabilities).unwrap(),
        })
        .await
        .unwrap();
    store.close().await;

    let pods_before = probe_pods(&scripted);
    let (text, ok, _api) = checked(&config, &scripted).await;
    assert!(ok, "{text}");
    assert_eq!(
        probe_pods(&scripted),
        pods_before + 5,
        "check did not probe with pods: {text}"
    );
    assert!(text.contains("backend `k8s`: probed now"), "{text}");
    assert!(
        !text.contains("the protections the Hub recorded for this Hub and runtime are taken"),
        "{text}"
    );
    assert!(!text.contains("taken from a record"), "{text}");
    // The Hub's own record is shown, and stays the Hub's.
    assert!(
        text.contains("protections last established by the Hub at"),
        "{text}"
    );
}

/// Before the Hub's first start there is no installation's id for the
/// probe pods to carry: the entry is not examined, the check says why and
/// counts it, and it makes no database.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_database_the_entry_is_not_examined_and_none_is_made() {
    let dir = scratch();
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
    let dir = scratch();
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

/// [6.4-J, C96 (3)] `check` on a Hub outside the cluster whose entry names
/// the floor's ConfigMap shows the fence at the API: the floor, a pod below
/// it refused by the policy and one with the host's epoch admitted, and the
/// policies by name, and no write to the floor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_shows_the_fence_at_the_api() {
    let dir = scratch();
    let floor = 1_700_000_000_000_i64;
    let (authority, api) = outside_cluster(Outside {
        floor: Some(floor),
        ..Outside::default()
    })
    .await;
    let mut config = outside_config(dir.path(), &authority, &api, MONTH, true);
    config.backends.first_mut().unwrap().epoch_floor = Some(FLOOR_MAP.to_owned());
    database(&config).await;
    let (text, ok) = openseat_hub::check::report(&config).await;
    // A correct fence fails nothing: no problem names the epoch, the
    // floor, the policy, a ConfigMap or the right to patch pods, and the
    // admission probes carry the epoch (none is refused for lacking it).
    // What is left is the test machine's own (its data directory is in
    // /tmp and on no NFS mount).
    let _ = ok;
    let about_fence: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("PROBLEM"))
        .filter(|l| {
            [
                "epoch",
                "floor",
                "ValidatingAdmissionPolicy",
                "ConfigMap",
                "patch pods",
            ]
            .iter()
            .any(|w| l.contains(w))
        })
        .collect();
    assert!(about_fence.is_empty(), "{about_fence:#?}\n{text}");
    assert!(
        text.contains("patch pods in the content namespace"),
        "{text}"
    );
    assert!(
        text.contains("get configmaps in the content namespace"),
        "{text}"
    );
    let lines = section(&text, FENCE);
    let has = |what: &str| lines.iter().any(|l| l.contains(what));
    assert!(has(&format!("the epoch floor is {floor}")), "{text}");
    assert!(
        has("a pod with no epoch was refused by the policy"),
        "{text}"
    );
    assert!(
        has(&format!(
            "a pod with the epoch {} was refused by the policy",
            floor - 1
        )),
        "{text}"
    );
    assert!(has("a pod with this host's epoch was admitted"), "{text}");
    assert!(has("is there"), "{text}");
    // The fence's part of `check` changes nothing: it reads the floor and
    // the policies and dry-runs, and never patches, replaces or deletes.
    for asked in api.asked() {
        assert!(
            !["PATCH", "PUT", "DELETE"].contains(&asked.method.as_str()),
            "{} {}",
            asked.method,
            asked.target
        );
    }
}

const FENCE: &str = "the fence at the API (several Hubs, a stale copy of the state)";

/// [6.4-J] Where the floor cannot be read, `check` fails and says that no
/// instance would start; an entry without `epoch_floor` has no such
/// section at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_from_outside_fails_an_unreadable_floor_and_skips_the_fence_without_one() {
    let dir = scratch();
    let (authority, api) = outside_cluster(Outside::default()).await;
    let mut config = outside_config(dir.path(), &authority, &api, MONTH, true);
    database(&config).await;
    let (text, _) = openseat_hub::check::report(&config).await;
    assert!(!text.contains("the fence at the API"), "{text}");
    config.backends.first_mut().unwrap().epoch_floor = Some(FLOOR_MAP.to_owned());
    let (text, ok) = openseat_hub::check::report(&config).await;
    assert!(!ok, "{text}");
    let lines = section(&text, FENCE);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("PROBLEM") && l.contains("the epoch floor cannot be read")),
        "{text}"
    );
}

/// The configuration of a Hub outside whose API is behind `hole`, which
/// drops what asks for a connection, and the API it is to have later.
async fn unreached(dir: &Path, hole: &Hole, floor: bool) -> (HubConfig, Api) {
    let (authority, api) = outside_cluster(Outside::default()).await;
    let mut config = outside_config(dir, &authority, &api, MONTH, true);
    let entry = config.backends.first_mut().unwrap();
    entry.api_server = Some(format!("https://127.0.0.1:{}", hole.addr.port()));
    entry.epoch_floor = floor.then(|| FLOOR_MAP.to_owned());
    openseat_hub::listener::install_crypto_provider();
    (config, api)
}

/// A Hub whose cluster's API drops its packets answers after one wait for
/// a connection, not after one for each thing its start asks. Meanwhile
/// nothing counts as established and no deployment is taken; once the API
/// is back the Hub asks it again by itself and probes its rules. (That
/// such an establishment ends with every protection established needs
/// probe pods, which this stand-in has none of: `kubernetes_protect` of
/// `openseat-exec` shows it.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hub_whose_api_drops_packets_answers_soon_and_asks_again() {
    if ran_in_a_process_of_its_own("a_hub_whose_api_drops_packets_answers_soon_and_asks_again") {
        return;
    }
    use openseat_hub::{listener, startup};
    let dir = scratch();
    let hole = Hole::new();
    let (config, api) = unreached(dir.path(), &hole, false).await;

    // As `serve` does it: it listens once the recovery is through.
    let began = std::time::Instant::now();
    let app = startup::build(config, None).await.unwrap();
    startup::recover(&app).await.unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = tcp.local_addr().unwrap();
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(listener::serve(
        startup::server(&app),
        tcp,
        None,
        stopping,
        Duration::from_secs(5),
    ));
    let live = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{at}/.openseat-hub/live"))
        .send()
        .await
        .unwrap();
    assert_eq!(live.status().as_u16(), 200);
    let took = began.elapsed();
    println!("the first answer after {took:?}");
    assert!(took < Duration::from_secs(15), "{took:?}");
    assert!(took >= Duration::from_secs(5), "no wait at all: {took:?}");

    let backend = &app.backends.get("k8s").unwrap().backend;
    for one in backend.capabilities().protections {
        assert!(
            !matches!(one.instances, openseat_exec::backend::Established::Tested),
            "{one:?} counts as established"
        );
    }
    let refused = app.backends.require_on("k8s").unwrap_err();
    assert_eq!(refused.code.as_str(), "isolation.protection_missing");
    assert!(api.asked().is_empty());

    let way = hole.open_to(api.addr).await;
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while !api.asked().iter().any(is_dry_run) {
        assert!(
            std::time::Instant::now() < until,
            "asked {} things, and no dry run",
            api.asked().len()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Reached, and still nothing it did not see.
    assert!(app.backends.require_on("k8s").is_err());
    let _ = stop.send(true);
    let _ = serving.await;
    way.abort();
}

/// A Hub that starts alone and cannot settle its epoch with the floor of
/// the fence at the API does not start, as before; it says so after one
/// wait for the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hub_alone_that_cannot_reach_the_floor_is_still_refused() {
    if ran_in_a_process_of_its_own("a_hub_alone_that_cannot_reach_the_floor_is_still_refused") {
        return;
    }
    let dir = scratch();
    let hole = Hole::new();
    let (config, _api) = unreached(dir.path(), &hole, true).await;
    let began = std::time::Instant::now();
    let Err(refused) = openseat_hub::startup::build(config, None).await else {
        panic!("it started");
    };
    assert!(refused.contains("cannot be settled"), "{refused}");
    assert!(refused.contains("no connection within 5 s"), "{refused}");
    assert!(began.elapsed() < Duration::from_secs(15));
}
