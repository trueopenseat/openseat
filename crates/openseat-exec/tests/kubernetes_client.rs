//! The client of the cluster's API and the cluster the machine uses
//! (stage 6, piece 6.1-C; C35, C42, C60), against a stand-in for the API
//! that gives answers written in the shape Kubernetes 1.37 gives them
//! (see `support/kube.rs` for where each fixture comes from). No cluster
//! is needed, and none was asked for these answers.

#[path = "support/kube.rs"]
mod kube;
#[path = "support/kube_api.rs"]
mod kube_api;

use kube::{fixture, fixture_text, member, plan, pod_page, settings};
use kube_api::{Api, Asked, Hole, Reply, tls_pair, tls_pair_for};
use openseat_exec::kubernetes::client::{
    Access, ApiClient, ApiConfig, ApiError, Refusal, WatchEvent,
};
use openseat_exec::kubernetes::pod::{PodKind, build};
use openseat_exec::kubernetes::{KubeCluster, WatchStep, differences};
use openseat_exec::remote::cluster::{Cluster, ClusterError, Sent};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PODS: &str = "/api/v1/namespaces/openseat-content/pods";
const SELECTOR: &str = "openseat.io/installation=inst-1,openseat.io/backend=k8s";

fn config(api: &Api) -> ApiConfig {
    ApiConfig {
        request_timeout: Duration::from_secs(10),
        retry: Duration::from_millis(5),
        retry_max: Duration::from_millis(20),
        ..ApiConfig::plain("127.0.0.1", api.addr.port(), "openseat-content")
    }
}

fn cluster(api: &Api) -> KubeCluster {
    KubeCluster::new(Arc::new(ApiClient::new(config(api))), settings())
}

fn refusal(name: &str) -> Reply {
    let cases = fixture("refusals.json");
    let case = cases
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no refusal `{name}`"))
        .clone();
    Reply::Json(
        u16::try_from(case["http"].as_u64().unwrap()).unwrap(),
        case["body"].to_string(),
    )
}

/// The API's 404 for a pod of the name: the fixture's body, naming the
/// pod that was asked for, as the real API does.
fn no_pod(path: &str) -> Reply {
    let name = path.rsplit('/').next().unwrap();
    let Reply::Json(code, body) = refusal("no such pod, or no such namespace") else {
        unreachable!()
    };
    Reply::Json(code, body.replace("openseat-pod-i-0001", name))
}

fn event(kind: &str, object: &Value) -> String {
    json!({"type": kind, "object": object}).to_string()
}

fn bookmark(version: &str) -> String {
    json!({"type": "BOOKMARK", "object": {
        "kind": "Pod", "apiVersion": "v1",
        "metadata": {"resourceVersion": version, "annotations": {"kubernetes.io/initial-events-end": "true"}},
    }})
    .to_string()
}

fn versioned(mut pod: Value, version: &str) -> Value {
    pod["metadata"]["resourceVersion"] = json!(version);
    pod
}

fn is_watch(asked: &Asked) -> bool {
    asked.query("watch").is_some()
}

// ---------------------------------------------------------------------
// Who the client is.

#[tokio::test]
async fn a_rotated_token_is_read_again_and_the_authority_is_checked() {
    let (authority, server) = tls_pair();
    let api = Api::tls(server, |_, _| {
        Reply::Json(200, fixture_text("pod-running.json"))
    })
    .await;
    let account = tempfile::tempdir().unwrap();
    std::fs::write(account.path().join("ca.crt"), &authority).unwrap();
    std::fs::write(account.path().join("token"), "token-one\n").unwrap();
    let client = ApiClient::new(ApiConfig::with_account(
        "127.0.0.1",
        api.addr.port(),
        account.path(),
        "openseat-content",
    ));
    assert!(
        client
            .get_pod("openseat-pod-i-0001")
            .await
            .unwrap()
            .is_some()
    );
    // The kubelet writes a new token in place (U-E9): the next request
    // carries it, on the connection that is already open too.
    std::fs::write(account.path().join("token"), "token-two\n").unwrap();
    assert!(
        client
            .get_pod("openseat-pod-i-0001")
            .await
            .unwrap()
            .is_some()
    );
    client
        .create_pod(&json!({"kind": "Pod"}), true)
        .await
        .unwrap();
    let asked = api.asked();
    assert_eq!(asked.len(), 3);
    assert_eq!(asked[0].headers["authorization"], "Bearer token-one");
    assert_eq!(asked[1].headers["authorization"], "Bearer token-two");
    assert_eq!(asked[2].headers["authorization"], "Bearer token-two");
    assert_eq!(
        asked[0].connection, asked[1].connection,
        "the connection is kept"
    );
    assert_ne!(
        asked[2].connection, asked[1].connection,
        "a create has its own"
    );
    assert_eq!(asked[0].headers["accept"], "application/json");
    assert_eq!(asked[2].target, format!("{PODS}?dryRun=All"));

    // A token file that is empty or gone settles nothing, and nothing is
    // sent without it.
    std::fs::write(account.path().join("token"), "\n").unwrap();
    assert!(matches!(
        client.get_pod("openseat-pod-i-0001").await,
        Err(ApiError::Transport(m)) if m.contains("token")
    ));
    std::fs::remove_file(account.path().join("token")).unwrap();
    assert!(matches!(
        client.get_pod("openseat-pod-i-0001").await,
        Err(ApiError::Transport(m)) if m.contains("token")
    ));
    assert_eq!(api.asked().len(), 3);

    // An API whose certificate another authority signed is not spoken to.
    let (other, _) = tls_pair();
    let stranger = tempfile::tempdir().unwrap();
    std::fs::write(stranger.path().join("ca.crt"), other).unwrap();
    std::fs::write(stranger.path().join("token"), "token-three").unwrap();
    let client = ApiClient::new(ApiConfig::with_account(
        "127.0.0.1",
        api.addr.port(),
        stranger.path(),
        "openseat-content",
    ));
    assert!(matches!(
        client.get_pod("openseat-pod-i-0001").await,
        Err(ApiError::Transport(m)) if m.contains("certificate")
    ));
    assert_eq!(api.asked().len(), 3, "the token never left");
}

#[tokio::test]
async fn a_certificate_of_the_right_authority_for_another_name_is_refused() {
    // The authority is the one the client trusts; the certificate it
    // signed is for another address and for a name, not for the address
    // the client connects to.
    for other in ["192.0.2.1", "kubernetes.default.svc"] {
        let (authority, server) = tls_pair_for(other);
        let api = Api::tls(server, |_, _| {
            Reply::Json(200, fixture_text("pod-running.json"))
        })
        .await;
        let account = tempfile::tempdir().unwrap();
        std::fs::write(account.path().join("ca.crt"), &authority).unwrap();
        std::fs::write(account.path().join("token"), "token-one\n").unwrap();
        let client = ApiClient::new(ApiConfig::with_account(
            "127.0.0.1",
            api.addr.port(),
            account.path(),
            "openseat-content",
        ));
        let answer = client.get_pod("openseat-pod-i-0001").await;
        assert!(
            matches!(&answer, Err(ApiError::Transport(m)) if m.contains("certificate")),
            "{other}: {answer:?}"
        );
        assert!(
            matches!(
                client.list_pods(SELECTOR).await,
                Err(ApiError::Transport(_))
            ),
            "{other}"
        );
        assert_eq!(api.asked().len(), 0, "{other}: the token never left");
    }
    // The same authority with a certificate for the right address: the
    // control.
    let (authority, server) = tls_pair_for("127.0.0.1");
    let api = Api::tls(server, |_, _| {
        Reply::Json(200, fixture_text("pod-running.json"))
    })
    .await;
    let account = tempfile::tempdir().unwrap();
    std::fs::write(account.path().join("ca.crt"), &authority).unwrap();
    std::fs::write(account.path().join("token"), "token-one\n").unwrap();
    let client = ApiClient::new(ApiConfig::with_account(
        "127.0.0.1",
        api.addr.port(),
        account.path(),
        "openseat-content",
    ));
    assert!(
        client
            .get_pod("openseat-pod-i-0001")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_token_is_sent_only_where_the_authority_is_checked() {
    // The configuration has no form that holds a token and no authority:
    // an account's directory gives both, and plain HTTP has neither.
    let account = tempfile::tempdir().unwrap();
    let with = ApiConfig::with_account("127.0.0.1", 6443, account.path(), "openseat-content");
    assert_eq!(
        with.access,
        Access::Tls {
            ca_file: account.path().join("ca.crt"),
            token_file: Some(account.path().join("token")),
        }
    );
    assert_eq!(
        ApiConfig::plain("127.0.0.1", 8001, "openseat-content").access,
        Access::Plain
    );
    // Over plain HTTP nothing is sent as a token, also with a token file
    // lying where an account's would be.
    let api = Api::plain(|_, _| Reply::Json(200, fixture_text("pod-running.json"))).await;
    let client = ApiClient::new(config(&api));
    assert!(
        client
            .get_pod("openseat-pod-i-0001")
            .await
            .unwrap()
            .is_some()
    );
    assert!(!api.asked()[0].headers.contains_key("authorization"));
    // An account whose authority file is gone: nothing is connected in
    // clear instead, and the token stays.
    std::fs::write(account.path().join("token"), "token-one\n").unwrap();
    let client = ApiClient::new(ApiConfig::with_account(
        "127.0.0.1",
        api.addr.port(),
        account.path(),
        "openseat-content",
    ));
    assert!(matches!(
        client.get_pod("openseat-pod-i-0001").await,
        Err(ApiError::Transport(m)) if m.contains("authority")
    ));
    assert_eq!(api.asked().len(), 1, "nothing more was asked");
}

// ---------------------------------------------------------------------
// A Hub outside the cluster (stage 6, §10.1, piece 6.4-B; C82, C83).

/// The keys directory of a Hub outside: the API's authority and a token
/// of the Hub's user, of mode 0600. The API as the entry names it.
fn outside_keys(authority: &str, port: u16) -> (tempfile::TempDir, ApiConfig) {
    use std::os::unix::fs::PermissionsExt;
    let keys = tempfile::tempdir().unwrap();
    std::fs::write(keys.path().join("kubernetes-ca.crt"), authority).unwrap();
    let token = keys.path().join("kubernetes-token");
    std::fs::write(&token, "token-one\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let entry: openseat_types::config::BackendConfig = toml::from_str(&format!(
        "name = \"k8s\"\nkind = \"kubernetes\"\n\
         api_server = \"https://127.0.0.1:{port}\"\n\
         api_ca_file = \"kubernetes-ca.crt\"\napi_token_file = \"kubernetes-token\""
    ))
    .unwrap();
    let api = entry.kubernetes_api(keys.path()).unwrap();
    (keys, ApiConfig::outside(&api, "openseat-content"))
}

/// Writes a new token beside the file and renames it into place, as the
/// operator's renewal does (C83).
fn renew(keys: &std::path::Path, token: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let new = keys.join("kubernetes-token.new");
    std::fs::write(&new, token).unwrap();
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(mode)).unwrap();
    std::fs::rename(&new, keys.join("kubernetes-token")).unwrap();
}

/// [6.4-B] The answers a cluster recorded replay through the API as a Hub
/// outside reaches it: the server, the authority and the token of its
/// entry, the token sent only over the checked connection.
#[tokio::test]
async fn recorded_answers_replay_through_the_api_a_hub_outside_is_given() {
    let pending = kube::recorded_path("pod-pending-recorded.json");
    let admitted = kube::recorded_path("pod-admitted-recorded.json");
    let (pending, admitted) = (
        std::fs::read_to_string(pending).unwrap(),
        std::fs::read_to_string(admitted).unwrap(),
    );
    let (authority, server) = tls_pair();
    let answers = (pending.clone(), admitted.clone());
    let api = Api::tls(server, move |asked, _| match asked.method.as_str() {
        "POST" => Reply::Json(201, answers.1.clone()),
        _ => Reply::Json(200, answers.0.clone()),
    })
    .await;
    let (_keys, cfg) = outside_keys(&authority, api.addr.port());
    assert!(cfg.outside);
    assert!(matches!(
        &cfg.access,
        Access::Tls {
            token_file: Some(_),
            ..
        }
    ));
    let client = ApiClient::new(cfg);
    let read = client
        .get_pod("openseat-pod-i-0001")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, serde_json::from_str::<Value>(&pending).unwrap());
    let made = client
        .create_pod(&json!({"kind": "Pod"}), true)
        .await
        .unwrap();
    assert_eq!(made, serde_json::from_str::<Value>(&admitted).unwrap());
    for asked in api.asked() {
        assert_eq!(asked.headers["authorization"], "Bearer token-one");
    }
}

/// [6.4-B] The token file of a Hub outside is read again at each request,
/// with its mode and owner (C83): a token renamed into place is used from
/// the next request, and a file whose mode is widened between two
/// requests stops the second, which is not sent, as an unreachable API.
/// Narrowed again, the next request goes.
#[tokio::test]
async fn a_renewed_token_is_used_next_and_a_widened_file_sends_nothing() {
    let (authority, server) = tls_pair();
    let api = Api::tls(server, |_, _| {
        Reply::Json(200, fixture_text("pod-running.json"))
    })
    .await;
    let (keys, cfg) = outside_keys(&authority, api.addr.port());
    let client = ApiClient::new(cfg);
    client.get_pod("openseat-pod-i-0001").await.unwrap();
    renew(keys.path(), "token-two\n", 0o600);
    client.get_pod("openseat-pod-i-0001").await.unwrap();
    let asked = api.asked();
    assert_eq!(asked[0].headers["authorization"], "Bearer token-one");
    assert_eq!(asked[1].headers["authorization"], "Bearer token-two");

    for mode in [0o640, 0o604, 0o644, 0o700, 0o4600] {
        renew(keys.path(), "token-three\n", mode);
        let answer = client.get_pod("openseat-pod-i-0001").await;
        let Err(ApiError::Transport(why)) = &answer else {
            panic!("{mode:o}: {answer:?}");
        };
        assert!(
            why.contains("kubernetes-token") && why.contains("0600"),
            "{why}"
        );
        assert_eq!(
            openseat_exec::kubernetes::mapping::api_reason(answer.as_ref().unwrap_err()),
            "backend.runtime_unavailable"
        );
        assert_eq!(api.asked().len(), 2, "{mode:o}: nothing was sent");
    }
    renew(keys.path(), "token-four\n", 0o400);
    client.get_pod("openseat-pod-i-0001").await.unwrap();
    assert_eq!(api.asked()[2].headers["authorization"], "Bearer token-four");

    // A token of a service account's directory, inside a cluster, is the
    // kubelet's: its mode and owner are not the Hub's to judge.
    let account = tempfile::tempdir().unwrap();
    std::fs::write(account.path().join("ca.crt"), &authority).unwrap();
    std::fs::write(account.path().join("token"), "token-in\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            account.path().join("token"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    }
    let inside = ApiClient::new(ApiConfig::with_account(
        "127.0.0.1",
        api.addr.port(),
        account.path(),
        "openseat-content",
    ));
    assert!(!inside.config().outside);
    inside.get_pod("openseat-pod-i-0001").await.unwrap();
}

/// [6.4-B] The owner of the token file is the Hub's user: any other owner,
/// and anything but a plain file, is refused, whatever the mode.
#[test]
fn a_token_file_of_another_owner_or_kind_is_refused() {
    use openseat_exec::kubernetes::client::token_file_fault;
    let me = 1000;
    assert_eq!(token_file_fault(0o100_600, me, me), None);
    assert_eq!(token_file_fault(0o100_400, me, me), None);
    for (mode, owner) in [
        (0o100_600, 0),
        (0o100_600, 1001),
        (0o100_640, me),
        (0o100_660, me),
        (0o100_602, me),
        (0o100_700, me),
        (0o102_600, me),
        (0o040_600, me),
        (0o020_600, me),
    ] {
        let fault = token_file_fault(mode, owner, me);
        assert!(fault.is_some(), "{mode:o} {owner}");
    }
    assert!(
        token_file_fault(0o100_600, 0, me)
            .unwrap()
            .contains("owned by")
    );
}

/// [6.4-B] The token file is opened without following a symbolic link
/// (C83): a link to a plain file of the Hub's user, of mode 0600, is
/// refused at the start and at each request, and nothing is sent. A token
/// is replaced by renaming a new file into place, never by a link.
#[tokio::test]
async fn a_token_file_that_is_a_symbolic_link_is_refused() {
    use openseat_exec::kubernetes::client::check_token_file;
    use std::os::unix::fs::PermissionsExt;
    let (authority, server) = tls_pair();
    let api = Api::tls(server, |_, _| {
        Reply::Json(200, fixture_text("pod-running.json"))
    })
    .await;
    let (keys, cfg) = outside_keys(&authority, api.addr.port());
    let token = keys.path().join("kubernetes-token");
    let real = keys.path().join("kubernetes-token.real");
    std::fs::write(&real, "token-linked\n").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::remove_file(&token).unwrap();
    std::os::unix::fs::symlink(&real, &token).unwrap();

    let why = check_token_file(&token).unwrap_err();
    assert!(
        why.contains("kubernetes-token") && why.contains("symbolic link"),
        "{why}"
    );
    let client = ApiClient::new(cfg);
    let answer = client.get_pod("openseat-pod-i-0001").await;
    let Err(ApiError::Transport(why)) = &answer else {
        panic!("{answer:?}");
    };
    assert!(why.contains("symbolic link"), "{why}");
    assert!(api.asked().is_empty(), "nothing was sent");
}

/// [6.4-B] A token file that is a FIFO is refused at once, at the start
/// and at each request: the open does not wait for a writer (C83).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_file_that_is_a_fifo_is_refused_without_waiting() {
    use openseat_exec::kubernetes::client::check_token_file;
    let (authority, server) = tls_pair();
    let api = Api::tls(server, |_, _| {
        Reply::Json(200, fixture_text("pod-running.json"))
    })
    .await;
    let (keys, cfg) = outside_keys(&authority, api.addr.port());
    let token = keys.path().join("kubernetes-token");
    std::fs::remove_file(&token).unwrap();
    let made = std::process::Command::new("mkfifo")
        .args(["-m", "600"])
        .arg(&token)
        .status()
        .unwrap();
    assert!(made.success());
    // A writer that frees any open that waits, so that a failing run ends.
    let unblock = |path: std::path::PathBuf| {
        std::thread::spawn(move || {
            use std::os::unix::fs::OpenOptionsExt;
            for _ in 0..50 {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(0o4000) // O_NONBLOCK
                    .open(&path);
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    };

    let (sender, received) = std::sync::mpsc::channel();
    let path = token.clone();
    std::thread::spawn(move || {
        let _ = sender.send(check_token_file(&path));
    });
    let judged = received.recv_timeout(Duration::from_secs(3));
    if judged.is_err() {
        unblock(token.clone());
    }
    let why = judged
        .expect("the start's judgement waited on the FIFO")
        .unwrap_err();
    assert!(why.contains("not a plain file"), "{why}");

    let client = ApiClient::new(cfg);
    let answer = tokio::time::timeout(
        Duration::from_secs(3),
        client.get_pod("openseat-pod-i-0001"),
    )
    .await;
    if answer.is_err() {
        unblock(token.clone()).join().unwrap();
    }
    let answer = answer.expect("a request waited on the FIFO");
    let Err(ApiError::Transport(why)) = &answer else {
        panic!("{answer:?}");
    };
    assert!(why.contains("not a plain file"), "{why}");
    assert!(api.asked().is_empty(), "nothing was sent");
}

/// [6.4-B] An answer `401` is an API that cannot be used now, as an
/// unreachable one (§1, C83): a list is unknown, a create is no refusal of
/// the pod, and nothing is deleted.
#[tokio::test]
async fn an_unauthorized_answer_closes_nothing() {
    let (authority, server) = tls_pair();
    let api = Api::tls(server, |_, _| refusal("the token is not accepted")).await;
    let (_keys, cfg) = outside_keys(&authority, api.addr.port());
    let cluster = KubeCluster::new(Arc::new(ApiClient::new(cfg)), settings());
    let listed = cluster.list("inst-1", "k8s").await;
    assert!(
        matches!(&listed, Err(ClusterError::Unavailable(m)) if m.contains("401")),
        "{listed:?}"
    );
    let plan = plan(PodKind::Service);
    let sent = cluster.planned(&plan).unwrap();
    let created = cluster.create(&plan, &sent).await;
    assert!(
        matches!(&created, Err(ClusterError::Unavailable(_))),
        "{created:?}"
    );
    assert_eq!(Refusal::Unauthorized.code(), "backend.runtime_unavailable");
    assert!(api.asked().iter().all(|a| a.method != "DELETE"));
}

/// [6.4-B] What `check` asks of the API from outside (C84): who the token
/// is for, by a `SelfSubjectReview`, and the API's clock, by its `Date`
/// header with the times the request was sent and answered.
#[tokio::test]
async fn the_account_and_the_clock_are_read_from_the_api() {
    let (authority, server) = tls_pair();
    let api = Api::tls(server, |asked, _| match asked.path() {
        "/apis/authentication.k8s.io/v1/selfsubjectreviews" => Reply::Json(
            201,
            json!({"apiVersion": "authentication.k8s.io/v1", "kind": "SelfSubjectReview",
                "metadata": {"creationTimestamp": null},
                "status": {"userInfo": {
                    "username": "system:serviceaccount:openseat:openseat-hub",
                    "uid": "0b8a3c1e-4b5f-4f43-9d2f-7f7e2a1c9b10",
                    "groups": ["system:serviceaccounts", "system:serviceaccounts:openseat",
                        "system:authenticated"]}}})
            .to_string(),
        ),
        _ => Reply::JsonWith(
            200,
            json!({"gitVersion": "v1.37.3"}).to_string(),
            vec![(
                "Date".to_owned(),
                kube_api::http_date(
                    std::time::SystemTime::now() + std::time::Duration::from_secs(30),
                ),
            )],
        ),
    })
    .await;
    let (_keys, cfg) = outside_keys(&authority, api.addr.port());
    let client = ApiClient::new(cfg);
    assert_eq!(
        client.who_am_i().await.unwrap(),
        "system:serviceaccount:openseat:openseat-hub"
    );
    let asked = api.asked();
    assert_eq!(asked[0].method, "POST");
    assert_eq!(asked[0].json()["kind"], "SelfSubjectReview");
    let clock = client.clock().await.unwrap();
    assert!(clock.sent <= clock.received);
    let date = clock.date.unwrap();
    let ahead = date.duration_since(clock.received).unwrap();
    assert!((28..=31).contains(&ahead.as_secs()), "{ahead:?}");
    // RFC 9110's own example, and what is no such date.
    use openseat_exec::kubernetes::client::parse_http_date;
    assert_eq!(
        parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(784_111_777))
    );
    for bad in [
        "Sunday, 06-Nov-94 08:49:37 GMT",
        "Sun, 06 Nov 1994 08:49:37 UTC",
        "Sun, 06 Foo 1994 08:49:37 GMT",
        "",
    ] {
        assert_eq!(parse_http_date(bad), None, "{bad}");
    }
}

/// [6.4-B] The token's end is read from its claims, unchecked, only to say
/// how long it has (C83). A token that is no JWT, or has no end, says
/// nothing.
#[test]
fn a_token_s_end_is_read_from_its_claims() {
    use base64::Engine as _;
    use openseat_exec::kubernetes::client::token_expiry;
    let part = |v: &Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
    let header = part(&json!({"alg": "RS256", "kid": "k"}));
    let token = format!(
        "{header}.{}.c2lnbmF0dXJl",
        part(
            &json!({"aud": ["https://kubernetes.default.svc"], "exp": 1_800_000_000,
            "sub": "system:serviceaccount:openseat:openseat-hub"})
        )
    );
    assert_eq!(token_expiry(&token), Some(1_800_000_000));
    let endless = format!("{header}.{}.c2ln", part(&json!({"sub": "x"})));
    assert_eq!(token_expiry(&endless), None);
    assert_eq!(token_expiry("not-a-jwt"), None);
    assert_eq!(token_expiry("a.!!!.b"), None);
}

// ---------------------------------------------------------------------
// Create, get, delete: the modelled answers, through the cluster.

#[tokio::test]
async fn the_modelled_answers_go_through_the_cluster() {
    let api = Api::plain(|asked, _| match (asked.method.as_str(), asked.path()) {
        ("POST", PODS) => Reply::Json(201, fixture_text("pod-admitted.json")),
        ("GET", "/api/v1/namespaces/openseat-content/pods/openseat-pod-i-0001") => {
            Reply::Json(200, fixture_text("pod-running.json"))
        }
        ("GET", "/version") => Reply::Json(
            200,
            json!({"major": "1", "minor": "37", "gitVersion": "v1.37.3+k3s1", "platform": "linux/amd64"}).to_string(),
        ),
        ("DELETE", "/api/v1/namespaces/openseat-content/pods/openseat-pod-i-0001") => {
            let mut going = fixture("pod-running.json");
            going["metadata"]["deletionTimestamp"] = json!("2026-11-03T10:30:30Z");
            going["metadata"]["deletionGracePeriodSeconds"] = json!(30);
            Reply::Json(200, going.to_string())
        }
        ("DELETE", "/api/v1/namespaces/openseat-content/pods/openseat-pod-i-0002") => {
            refusal("a delete whose UID is not the pod's")
        }
        (_, path) => no_pod(path),
    })
    .await;
    let cluster = cluster(&api);
    let plan = plan(PodKind::Service);

    // Create: the pod that is sent is the builder's, and the admitted pod
    // is the planned one.
    let sent = cluster.planned(&plan).unwrap();
    let pod = cluster.create(&plan, &sent).await.unwrap();
    assert_eq!(pod.uid, kube::POD_UID);
    assert_eq!(cluster.differences(&sent, &pod), Vec::<String>::new());
    let asked = api.asked();
    assert_eq!(asked[0].method, "POST");
    assert_eq!(asked[0].target, PODS);
    assert_eq!(asked[0].headers["content-type"], "application/json");
    assert_eq!(asked[0].json(), build(&settings(), &plan).unwrap());

    // Get: the running pod, and one that is not there.
    let running = cluster.get("openseat-pod-i-0001").await.unwrap().unwrap();
    assert!(running.agent_running);
    assert_eq!(running.address, Some("198.51.100.17:7443".parse().unwrap()));
    assert_eq!(running.node.as_deref(), Some("node-1"));
    assert_eq!(cluster.differences(&sent, &running), Vec::<String>::new());
    assert!(cluster.get("openseat-pod-i-0404").await.unwrap().is_none());

    // Delete carries the UID it expects; a pod that is gone is deleted
    // already; a pod of another UID stays (U-E9).
    cluster
        .delete("openseat-pod-i-0001", Some(kube::POD_UID))
        .await
        .unwrap();
    let delete = api
        .asked()
        .into_iter()
        .rfind(|a| a.method == "DELETE")
        .unwrap();
    assert_eq!(
        delete.json()["preconditions"],
        json!({"uid": kube::POD_UID})
    );
    assert_eq!(delete.json()["kind"], "DeleteOptions");
    cluster
        .delete("openseat-pod-i-0404", Some("any"))
        .await
        .unwrap();
    assert_eq!(
        cluster
            .delete(
                "openseat-pod-i-0002",
                Some("11111111-2222-4333-8444-555555555555")
            )
            .await,
        Err(ClusterError::Changed)
    );
    cluster.delete("openseat-pod-i-0001", None).await.unwrap();
    let last = api
        .asked()
        .into_iter()
        .rfind(|a| a.method == "DELETE")
        .unwrap();
    assert!(last.json().get("preconditions").is_none());

    assert_eq!(cluster.client().version().await.unwrap(), "v1.37.3+k3s1");
}

#[tokio::test]
async fn a_refused_create_is_what_the_machine_acts_on() {
    let which = Arc::new(Mutex::new(String::new()));
    let now = which.clone();
    let api = Api::plain(move |_, _| {
        let name = now.lock().unwrap().clone();
        match name.as_str() {
            "hangup" => Reply::Hangup,
            "not a pod" => Reply::Json(201, "{\"kind\":\"Status\"}".to_owned()),
            "not json" => Reply::Json(201, "<html>".to_owned()),
            name => refusal(name),
        }
    })
    .await;
    let cluster = cluster(&api);
    let plan = plan(PodKind::Service);
    let sent = cluster.planned(&plan).unwrap();
    let answer = async |name: &str| {
        name.clone_into(&mut which.lock().unwrap());
        cluster.create(&plan, &sent).await.unwrap_err()
    };
    for name in [
        "an admission rule of the chart refuses the pod",
        "the Pod Security level refuses the pod",
        "the Hub's account has no right to create pods there",
        "a quota that demands a limit the pod does not set",
        "the API's own validation refuses a sub-path",
        "the object is larger than the API takes",
        "the request itself cannot be read",
    ] {
        assert!(
            matches!(answer(name).await, ClusterError::Refused(_)),
            "{name}"
        );
    }
    let ClusterError::Refused(why) = answer("an admission rule of the chart refuses the pod").await
    else {
        panic!()
    };
    assert!(
        why.contains("shareProcessNamespace must not be set (C49)"),
        "{why}"
    );
    assert!(matches!(
        answer("the namespace's quota has no room").await,
        ClusterError::Quota(m) if m.contains("exceeded quota")
    ));
    assert_eq!(
        answer("a pod of that name exists").await,
        ClusterError::Exists
    );
    // Anything else settles nothing: the pod is looked for by its name
    // before anything is made again (§6).
    for name in [
        "the token is not accepted",
        "no such pod, or no such namespace",
        "the API asks the client to slow down",
        "the API fails inside",
        "the API is not ready",
        "an answer of no known kind",
        "hangup",
        "not a pod",
        "not json",
    ] {
        assert!(
            matches!(answer(name).await, ClusterError::Unavailable(_)),
            "{name}"
        );
    }
    // A create is sent once, whatever happens to it (U-E9).
    let posts = api.asked().iter().filter(|a| a.method == "POST").count();
    assert_eq!(posts, 19);

    // A plan that cannot become a pod never reaches the API: there is
    // nothing to send for it.
    let mut empty = plan.clone();
    empty.content = None;
    assert!(matches!(
        cluster.planned(&empty),
        Err(ClusterError::Refused(_))
    ));
    assert_eq!(api.asked().len(), 19);
}

#[tokio::test]
async fn a_pod_changed_at_admission_is_answered_with_its_differences() {
    // A limit range adds a CPU limit to the agent, and a webhook adds a
    // container: the create call answers the pod as it was admitted.
    let api = Api::plain(|_, _| {
        let mut admitted = fixture("pod-admitted.json");
        admitted["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!("200m");
        admitted["metadata"]["annotations"]["kubernetes.io/limit-ranger"] =
            json!("LimitRanger plugin set: cpu limit for container agent");
        admitted["spec"]["containers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "mesh", "image": "registry.example.com/mesh/proxy:1"}));
        Reply::Json(201, admitted.to_string())
    })
    .await;
    let cluster = cluster(&api);
    let plan = plan(PodKind::Service);
    let sent = cluster.planned(&plan).unwrap();
    let pod = cluster.create(&plan, &sent).await.unwrap();
    let differs = cluster.differences(&sent, &pod);
    assert_eq!(differs.len(), 2, "{differs:?}");
    assert!(
        differs[0].starts_with("spec.containers[agent].resources.limits.cpu is 200m")
            && differs[0].contains("LimitRanger plugin set: cpu limit for container agent"),
        "{differs:?}"
    );
    assert!(
        differs[1].starts_with("spec.containers[mesh] is "),
        "{differs:?}"
    );
}

/// A pod is compared with what was sent for it, as its row keeps it, and
/// not with a pod planned again: a Hub that was upgraded meanwhile (the
/// agent's image, a CPU limit for the agent, the AppArmor profile, the
/// operator's base definition) finds the pods it made before as they
/// were meant, and leaves them alone.
#[tokio::test]
async fn settings_that_changed_since_a_pod_was_made_do_not_make_it_differ() {
    let api = Api::plain(|asked, _| match asked.method.as_str() {
        "POST" => Reply::Json(201, fixture_text("pod-admitted.json")),
        _ => Reply::Json(200, fixture_text("pod-running.json")),
    })
    .await;
    let plan = plan(PodKind::Service);
    let before = cluster(&api);
    let record = Sent {
        pod: before.planned(&plan).unwrap(),
        expected: plan.expected.clone(),
        binds: true,
    }
    .to_text()
    .unwrap();
    let sent = Sent::of_row(Some(&record)).unwrap();
    before.create(&plan, &sent.pod).await.unwrap();
    // What was sent is what the row holds, to the byte.
    assert_eq!(api.asked()[0].json(), sent.pod);

    // The Hub after an upgrade of its chart, started again: it has the
    // row and other settings.
    let mut upgraded = settings();
    upgraded.agent_image = "registry.example.com/openseat/agent:9.9.9".to_owned();
    upgraded.agent_cpu_limit = Some("2".to_owned());
    upgraded.apparmor_profile = "openseat-content-2".to_owned();
    let after = KubeCluster::new(Arc::new(ApiClient::new(config(&api))), upgraded.clone());
    let again = build(&upgraded, &plan).unwrap();
    assert!(
        differences(&again, &fixture("pod-running.json")).len() >= 3,
        "a pod planned again would differ in each setting"
    );
    let found = after.get("openseat-pod-i-0001").await.unwrap().unwrap();
    let sent = Sent::of_row(Some(&record)).unwrap();
    assert_eq!(sent.expected, plan.expected);
    assert_eq!(after.differences(&sent.pod, &found), Vec::<String>::new());
}

/// Nothing is left out for a pod that is found again: an `--authority`
/// argument that a webhook changed at admission is a difference for the
/// Hub that sent the pod, and as much for one that starts later and has
/// only the row, whether or not the first ever compared the pod.
#[tokio::test]
async fn a_changed_authority_argument_is_a_difference_also_for_a_pod_found_again() {
    let webhook = "-----BEGIN CERTIFICATE-----\nsomeone else's\n-----END CERTIFICATE-----\n";
    let api = Api::plain(move |_, _| {
        let mut admitted = fixture("pod-running.json");
        let args = admitted["spec"]["containers"][0]["args"]
            .as_array_mut()
            .unwrap();
        let at = args.iter().position(|a| a == "--authority").unwrap();
        args[at + 1] = json!(webhook);
        Reply::Json(200, admitted.to_string())
    })
    .await;
    let plan = plan(PodKind::Service);
    let first = cluster(&api);
    let record = Sent {
        pod: first.planned(&plan).unwrap(),
        expected: plan.expected.clone(),
        binds: true,
    }
    .to_text()
    .unwrap();
    // The first Hub sent the pod and stopped before it compared the
    // answer. The next one has the row, and whatever authorities the Hub
    // has by then: they are not what the pod was sent with.
    drop(first);
    let next = cluster(&api);
    let found = next.get("openseat-pod-i-0001").await.unwrap().unwrap();
    let sent = Sent::of_row(Some(&record)).unwrap();
    let differs = next.differences(&sent.pod, &found);
    assert_eq!(differs.len(), 1, "{differs:?}");
    assert!(
        differs[0].starts_with("spec.containers[agent].args is "),
        "{differs:?}"
    );
    // An added authority, beside the Hub's own, as much.
    let mut added = fixture("pod-running.json");
    let args = added["spec"]["containers"][0]["args"]
        .as_array_mut()
        .unwrap();
    args.push(json!("--authority"));
    args.push(json!(webhook));
    let added = openseat_exec::kubernetes::mapping::pod_of(&added, 7443).unwrap();
    assert_eq!(next.differences(&sent.pod, &added).len(), 1);
    // A row without the record, or with one that cannot be read, has
    // nothing to compare with, and says so.
    assert!(Sent::of_row(None).is_err());
    assert!(Sent::of_row(Some("{\"pod\"")).is_err());
}

#[tokio::test]
async fn a_pending_pod_that_says_nothing_is_explained_by_its_events() {
    let api = Api::plain(|asked, _| {
        if asked.path() == "/api/v1/namespaces/openseat-content/events" {
            return Reply::Json(200, fixture_text("events-apparmor.json"));
        }
        let mut pod = fixture("pod-apparmor-runtime.json");
        pod["status"]
            .as_object_mut()
            .unwrap()
            .remove("initContainerStatuses");
        Reply::Json(200, pod.to_string())
    })
    .await;
    let cluster = cluster(&api);
    let pod = cluster.get("openseat-pod-i-0001").await.unwrap().unwrap();
    let Some(openseat_exec::remote::cluster::Waiting::Runtime(why)) = pod.waiting else {
        panic!("{:?}", pod.waiting);
    };
    assert!(
        why.contains("node-2") && why.contains("openseat-content-1"),
        "{why}"
    );
    let events = api
        .asked()
        .into_iter()
        .find(|a| a.path().ends_with("/events"))
        .unwrap();
    assert_eq!(
        events.query("fieldSelector").unwrap(),
        format!(
            "involvedObject.kind=Pod,involvedObject.name=openseat-pod-i-0001,involvedObject.uid={}",
            kube::POD_UID
        )
    );
}

#[tokio::test]
async fn the_events_of_a_pending_pod_are_asked_seldom_and_an_unfinished_answer_says_nothing() {
    let silent = || {
        let mut pod = fixture("pod-apparmor-runtime.json");
        pod["status"]
            .as_object_mut()
            .unwrap()
            .remove("initContainerStatuses");
        pod
    };
    // Poll after poll of the same pending pod: its events are listed once
    // within the time, and each `get` has the answer.
    let api = Api::plain(move |asked, _| {
        if asked.path().ends_with("/events") {
            return Reply::Json(200, fixture_text("events-apparmor.json"));
        }
        Reply::Json(200, silent().to_string())
    })
    .await;
    let cluster = crate::cluster(&api);
    for _ in 0..5 {
        let pod = cluster.get("openseat-pod-i-0001").await.unwrap().unwrap();
        assert!(pod.waiting.is_some());
    }
    let asked = api.asked();
    assert_eq!(
        asked
            .iter()
            .filter(|a| a.path().ends_with("/events"))
            .count(),
        1
    );
    assert_eq!(asked.len(), 6);

    // A list of events that does not end within its pages is not an
    // answer: the pod waits for nothing that is known, and no more than
    // the bounded number of pages was read.
    let api = Api::plain(move |asked, _| {
        if asked.path().ends_with("/events") {
            let mut page = fixture("events-apparmor.json");
            page["metadata"]["continue"] = json!("more");
            return Reply::Json(200, page.to_string());
        }
        Reply::Json(200, silent().to_string())
    })
    .await;
    let cluster = crate::cluster(&api);
    let pod = cluster.get("openseat-pod-i-0001").await.unwrap().unwrap();
    assert_eq!(pod.waiting, None);
    assert_eq!(
        api.asked()
            .iter()
            .filter(|a| a.path().ends_with("/events"))
            .count(),
        usize::try_from(openseat_exec::kubernetes::client::EVENT_PAGES).unwrap()
    );
    // Events that cannot be listed at all: the `get` still answers the
    // pod.
    let api = Api::plain(move |asked, _| {
        if asked.path().ends_with("/events") {
            return refusal("the API is not ready");
        }
        Reply::Json(200, silent().to_string())
    })
    .await;
    let cluster = crate::cluster(&api);
    let pod = cluster.get("openseat-pod-i-0001").await.unwrap().unwrap();
    assert_eq!(pod.waiting, None);
    // A pod that is not pending is asked no events at all.
    let api = Api::plain(|_, _| Reply::Json(200, fixture_text("pod-running.json"))).await;
    let cluster = crate::cluster(&api);
    cluster.get("openseat-pod-i-0001").await.unwrap().unwrap();
    assert_eq!(api.asked().len(), 1);
}

#[tokio::test]
async fn events_that_do_not_come_do_not_hold_a_get_for_long() {
    use openseat_exec::kubernetes::cluster::EVENTS_TIMEOUT;
    let api = Api::plain(move |asked, _| {
        if asked.path().ends_with("/events") {
            // The request is read and never answered.
            return Reply::LinesThenSilence(Vec::new());
        }
        let mut pod = fixture("pod-apparmor-runtime.json");
        pod["status"]
            .as_object_mut()
            .unwrap()
            .remove("initContainerStatuses");
        Reply::Json(200, pod.to_string())
    })
    .await;
    // The time is far below a request's own (10 s here).
    assert!(EVENTS_TIMEOUT <= Duration::from_secs(5));
    let wait = Duration::from_millis(300);
    let cluster = cluster(&api).with_events_timeout(wait);
    let started = std::time::Instant::now();
    let pod = cluster.get("openseat-pod-i-0001").await.unwrap().unwrap();
    assert_eq!(pod.waiting, None, "no information, not an answer");
    let took = started.elapsed();
    assert!(took >= wait && took < Duration::from_secs(5), "{took:?}");
    // And the next poll does not ask again so soon.
    let started = std::time::Instant::now();
    cluster.get("openseat-pod-i-0001").await.unwrap().unwrap();
    assert!(started.elapsed() < wait, "the events were asked again");
}

// ---------------------------------------------------------------------
// Lists (C35).

/// 600 pods in pages of 250, as U-E8 read them: three pages.
fn pages(asked: &Asked) -> Reply {
    let all: Vec<Value> = (0..600).map(member).collect();
    let (from, to, next) = match asked.query("continue").as_deref() {
        None => (0, 250, Some("page-2")),
        Some("page-2") => (250, 500, Some("page-3")),
        Some("page-3") => (500, 600, None),
        Some(other) => panic!("an unknown continuation {other}"),
    };
    let remaining = next.map(|_| (600 - to) as u64);
    Reply::Json(
        200,
        pod_page(&all[from..to], "9071", next, remaining).to_string(),
    )
}

#[tokio::test]
async fn a_list_is_read_in_pages_of_250_until_the_continuation_ends() {
    let api = Api::plain(|asked, _| pages(asked)).await;
    let cluster = cluster(&api);
    let list = cluster.list("inst-1", "k8s").await.unwrap();
    assert!(list.complete);
    assert_eq!(list.pods.len(), 600);
    assert_eq!(list.pods[0].name, "openseat-pod-i-0000");
    assert_eq!(list.pods[599].name, "openseat-pod-i-0599");
    let asked = api.asked();
    assert_eq!(asked.len(), 3);
    for a in &asked {
        assert_eq!(a.path(), PODS);
        assert_eq!(a.query("limit").as_deref(), Some("250"));
        assert_eq!(a.query("labelSelector").as_deref(), Some(SELECTOR));
        assert!(a.query("watch").is_none());
    }
    assert_eq!(asked[0].query("continue"), None);
    assert_eq!(asked[1].query("continue").as_deref(), Some("page-2"));
    assert_eq!(asked[2].query("continue").as_deref(), Some("page-3"));
    // The version of the list is its first page's: where a watch starts.
    let listed = cluster.client().list_pods(SELECTOR).await.unwrap();
    assert_eq!((listed.complete, listed.pages), (true, 3));
    assert_eq!(listed.version.as_deref(), Some("9071"));
}

#[tokio::test]
async fn an_answer_is_read_up_to_its_bound_and_a_page_too_large_is_asked_for_in_halves() {
    // Each member is padded to about 3 kB; a page may be 8 kB, so two fit
    // and three do not.
    let big = |number: usize| {
        let mut pod = member(number);
        pod["metadata"]["annotations"]["example.com/padding"] = json!("x".repeat(1024));
        pod
    };
    let one = big(1).to_string().len();
    let bound = one * 2 + one / 2;
    let api = Api::plain(move |asked, _| {
        if asked.path() != PODS {
            // One object beyond the bound of an object.
            return Reply::Json(200, big(1).to_string());
        }
        // Seven pods, read from where the continuation says, as many as
        // `limit` allows.
        let limit: usize = asked.query("limit").unwrap().parse().unwrap();
        let from: usize = asked.query("continue").map_or(1, |c| c.parse().unwrap());
        let until = (from + limit).min(8);
        let items: Vec<Value> = (from..until).map(big).collect();
        let next = (until < 8).then(|| until.to_string());
        Reply::Json(
            200,
            pod_page(&items, "9000", next.as_deref(), None).to_string(),
        )
    })
    .await;
    let cfg = ApiConfig {
        page: 8,
        max_page: bound,
        max_object: one / 2,
        ..config(&api)
    };
    let client = ApiClient::new(cfg);
    let listed = client.list_pods(SELECTOR).await.unwrap();
    assert!(listed.complete, "{:?}", listed.why);
    let names: Vec<String> = listed
        .items
        .iter()
        .map(|p| p["metadata"]["name"].as_str().unwrap().to_owned())
        .collect();
    let want: Vec<String> = (1..8).map(|n| format!("openseat-pod-i-{n:04}")).collect();
    assert_eq!(names, want, "every pod once, in order");
    // 8 and 4 were too large; 2 fits, and stays the size of the pages
    // that follow.
    let limits: Vec<String> = api
        .asked()
        .iter()
        .map(|a| a.query("limit").unwrap())
        .collect();
    assert_eq!(limits, ["8", "4", "2", "2", "2", "2"]);
    // An object beyond its bound settles nothing, and is not a pod.
    assert!(matches!(
        client.get_pod("openseat-pod-i-0001").await,
        Err(ApiError::Transport(m)) if m.contains("larger than")
    ));
    // A page that is too large with one item in it cannot be halved: the
    // list is unknown, not empty.
    let small = ApiClient::new(ApiConfig {
        page: 8,
        max_page: one / 2,
        ..config(&api)
    });
    assert!(matches!(
        small.list_pods(SELECTOR).await,
        Err(ApiError::Transport(m)) if m.contains("larger than")
    ));
    // The bounds a configuration starts with.
    let cfg = config(&api);
    assert_eq!(cfg.max_object, 4 * 1024 * 1024);
    assert_eq!(cfg.max_page, 32 * 1024 * 1024);
}

#[tokio::test]
async fn a_list_whose_pages_were_halved_may_have_as_many_more_pages() {
    // A pod's events are read in at most two pages of the configured
    // size. Seven events of about 3 kB each, in pages of at most 8 kB:
    // the page of 8 is halved twice, and the four pages of 2 that follow
    // are no more than two pages of 8 would have held.
    let big = |number: usize| {
        let mut item = member(number);
        item["metadata"]["annotations"]["example.com/padding"] = json!("x".repeat(1024));
        item
    };
    let one = big(1).to_string().len();
    let api = Api::plain(move |asked, _| {
        let limit: usize = asked.query("limit").unwrap().parse().unwrap();
        let from: usize = asked.query("continue").map_or(1, |c| c.parse().unwrap());
        let until = (from + limit).min(8);
        let items: Vec<Value> = (from..until).map(big).collect();
        let next = (until < 8).then(|| until.to_string());
        Reply::Json(
            200,
            pod_page(&items, "9000", next.as_deref(), None).to_string(),
        )
    })
    .await;
    let client = ApiClient::new(ApiConfig {
        page: 8,
        max_page: one * 2 + one / 2,
        ..config(&api)
    });
    let listed = client
        .pod_events("openseat-pod-i-0001", "uid-1")
        .await
        .unwrap();
    assert!(listed.complete, "{:?}", listed.why);
    assert_eq!((listed.items.len(), listed.pages), (7, 4));
    // The cap still holds for what is read: with pages of one item, two
    // pages of 8 are 16 pages, and a list that never ends is cut there.
    let endless = Api::plain(move |asked, _| {
        let limit: usize = asked.query("limit").unwrap().parse().unwrap();
        let items: Vec<Value> = (0..limit).map(big).collect();
        Reply::Json(
            200,
            pod_page(&items, "9000", Some("more"), None).to_string(),
        )
    })
    .await;
    let client = ApiClient::new(ApiConfig {
        page: 8,
        max_page: one + one / 2,
        ..config(&endless)
    });
    let listed = client
        .pod_events("openseat-pod-i-0001", "uid-1")
        .await
        .unwrap();
    assert!(!listed.complete);
    assert_eq!(listed.pages, 16);
}

#[tokio::test]
async fn a_truncated_or_expired_list_is_unknown_never_empty() {
    let mode = Arc::new(Mutex::new("expired"));
    let now = mode.clone();
    let api = Api::plain(move |asked, _| {
        let mode = *now.lock().unwrap();
        let later = asked.query("continue").is_some();
        match (mode, later) {
            // The continuation is refused as too old.
            ("expired", true) => refusal("a list's continuation is too old"),
            // The connection is cut in the middle of the list.
            ("cut", true) => Reply::Hangup,
            // A later page fails inside the API.
            ("failing", true) => refusal("the API fails inside"),
            // A later page is not a list at all.
            ("garbled", true) => Reply::Json(200, "{\"items\": 7}".to_owned()),
            // The first page already fails.
            ("down", _) => Reply::Hangup,
            ("refused", _) => refusal("the API is not ready"),
            ("not a list", _) => Reply::Json(200, fixture_text("pod-running.json")),
            // A list with a member that is no pod.
            ("strange member", _) => Reply::Json(
                200,
                pod_page(&[member(1), json!({"metadata": {}})], "9071", None, None).to_string(),
            ),
            // No pods at all, and the list says so.
            ("empty", _) => Reply::Json(200, pod_page(&[], "9071", None, None).to_string()),
            _ => pages(asked),
        }
    })
    .await;
    let cluster = cluster(&api);
    for cut in ["expired", "cut", "failing", "garbled"] {
        *mode.lock().unwrap() = cut;
        // What the client says: a list that is not complete, with why.
        let listed = cluster.client().list_pods(SELECTOR).await.unwrap();
        assert!(!listed.complete, "{cut}");
        assert_eq!(listed.items.len(), 250, "{cut}");
        assert!(listed.why.is_some(), "{cut}");
        // What the machine reads: nothing is concluded from it.
        let list = cluster.list("inst-1", "k8s").await.unwrap();
        assert!(!list.complete, "{cut}");
    }
    for failed in ["down", "refused", "not a list"] {
        *mode.lock().unwrap() = failed;
        assert!(
            matches!(
                cluster.list("inst-1", "k8s").await,
                Err(ClusterError::Unavailable(_))
            ),
            "{failed}"
        );
    }
    *mode.lock().unwrap() = "strange member";
    let list = cluster.list("inst-1", "k8s").await.unwrap();
    assert!(!list.complete);
    assert_eq!(list.pods.len(), 1);
    // Only a list that was read to its end is empty.
    *mode.lock().unwrap() = "empty";
    let list = cluster.list("inst-1", "k8s").await.unwrap();
    assert!(list.complete);
    assert!(list.pods.is_empty());
    // The expired continuation is the API's `410`, as the client names it.
    *mode.lock().unwrap() = "expired";
    let direct = cluster
        .client()
        .list(PODS, "continue=page-2")
        .await
        .unwrap_err();
    assert!(direct.is_expired());
    assert!(matches!(
        direct,
        ApiError::Refused {
            refusal: Refusal::Expired,
            status: 410,
            ..
        }
    ));
}

// ---------------------------------------------------------------------
// Watches (C60).

#[tokio::test]
async fn a_watch_is_read_event_by_event_with_bookmarks() {
    let api = Api::plain(|_, _| {
        Reply::Lines(vec![
            event("ADDED", &versioned(member(1), "9072")),
            event("MODIFIED", &versioned(member(1), "9075")),
            bookmark("9080"),
            event("DELETED", &versioned(member(1), "9081")),
        ])
    })
    .await;
    let client = ApiClient::new(config(&api));
    let mut watch = client.watch_pods(SELECTOR, "9071").await.unwrap();
    assert!(matches!(
        watch.next().await.unwrap(),
        Some(WatchEvent::Added(_))
    ));
    assert!(matches!(
        watch.next().await.unwrap(),
        Some(WatchEvent::Modified(_))
    ));
    assert_eq!(
        watch.next().await.unwrap(),
        Some(WatchEvent::Bookmark("9080".to_owned()))
    );
    assert!(matches!(
        watch.next().await.unwrap(),
        Some(WatchEvent::Deleted(_))
    ));
    // The API ends a watch at its time limit.
    assert_eq!(watch.next().await.unwrap(), None);
    let asked = &api.asked()[0];
    assert_eq!(asked.path(), PODS);
    assert_eq!(asked.query("watch").as_deref(), Some("1"));
    assert_eq!(asked.query("allowWatchBookmarks").as_deref(), Some("true"));
    assert_eq!(asked.query("resourceVersion").as_deref(), Some("9071"));
    assert_eq!(asked.query("labelSelector").as_deref(), Some(SELECTOR));
    assert_eq!(asked.query("timeoutSeconds").as_deref(), Some("240"));
}

#[tokio::test]
async fn a_too_old_watch_restarts_the_list_in_both_forms() {
    let lists = Arc::new(AtomicUsize::new(0));
    let counted = lists.clone();
    let api = Api::plain(move |asked, _| {
        if !is_watch(asked) {
            // Each list is read at a later version.
            let n = counted.fetch_add(1, Ordering::SeqCst);
            let (version, pods) = match n {
                0 => ("948", vec![member(1), member(2)]),
                1 => ("2730", vec![member(1), member(2)]),
                _ => ("9034", vec![member(1), member(2), member(3)]),
            };
            return Reply::Json(200, pod_page(&pods, version, None, None).to_string());
        }
        match asked.query("resourceVersion").as_deref() {
            // The first form: an HTTP 410.
            Some("948") => Reply::Json(410, fixture_text("watch-too-old-http.json")),
            // A change, a bookmark, and the end at the time limit.
            Some("2730") => Reply::Lines(vec![
                event("ADDED", &versioned(member(3), "2731")),
                bookmark("2740"),
            ]),
            // The second form, as k3s 1.37 sent it (U-E9): an ERROR event
            // with 410 Expired inside an HTTP 200.
            Some("2740") => Reply::Lines(vec![fixture_text("watch-too-old-event.json")]),
            Some("9034") => {
                Reply::LinesThenSilence(vec![event("MODIFIED", &versioned(member(2), "9035"))])
            }
            other => panic!("a watch from {other:?}"),
        }
    })
    .await;
    let cluster = cluster(&api);
    let mut watch = cluster.watch("inst-1", "k8s");

    let WatchStep::Listed(first) = watch.next().await else {
        panic!("no list")
    };
    assert_eq!(first.len(), 2);
    // HTTP 410: the list is read again, and nothing was said in between.
    let WatchStep::Listed(second) = watch.next().await else {
        panic!("the first form did not restart the list")
    };
    assert_eq!(second.len(), 2);
    assert_eq!(watch.lists(), 2);
    let WatchStep::Changed(added) = watch.next().await else {
        panic!("no change")
    };
    assert_eq!(added.name, "openseat-pod-i-0003");
    // The watch ended at its time limit and went on from the bookmark's
    // version, where the API answered the ERROR event: a list again.
    let WatchStep::Listed(third) = watch.next().await else {
        panic!("the second form did not restart the list")
    };
    assert_eq!(third.len(), 3);
    assert_eq!(watch.lists(), 3);
    let WatchStep::Changed(changed) = watch.next().await else {
        panic!("no change")
    };
    assert_eq!(changed.name, "openseat-pod-i-0002");

    let watches: Vec<String> = api
        .asked()
        .iter()
        .filter(|a| is_watch(a))
        .map(|a| a.query("resourceVersion").unwrap())
        .collect();
    assert_eq!(watches, ["948", "2730", "2740", "9034"]);
    assert_eq!(lists.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn after_an_api_restart_the_watch_restarts_from_a_list_and_closes_nothing_before_it_is_complete()
 {
    // The phases of U-E9's restart of the API server.
    const UP: usize = 0;
    const DOWN: usize = 1;
    const BACK: usize = 2;
    let phase = Arc::new(AtomicUsize::new(UP));
    let lists_after = Arc::new(AtomicUsize::new(0));
    let (now, counted) = (phase.clone(), lists_after.clone());
    let api = Api::plain(move |asked, _| {
        let watch = is_watch(asked);
        match now.load(Ordering::SeqCst) {
            UP if watch => {
                // The watch is cut when the API server stops.
                Reply::LinesThenCut(vec![event("MODIFIED", &versioned(member(2), "9033"))])
            }
            UP => Reply::Json(
                200,
                pod_page(&[member(1), member(2), member(3)], "9030", None, None).to_string(),
            ),
            // While it is down nothing answers.
            DOWN => Reply::Hangup,
            _ if watch => match asked.query("resourceVersion").as_deref() {
                // One revision behind is already too old after the
                // restart, as U-E9 saw it; the event is written by hand
                // in the API's form.
                Some("9033") => Reply::Lines(vec![fixture_text("watch-too-old-event.json")]),
                Some("9050") => {
                    Reply::LinesThenSilence(vec![event("DELETED", &versioned(member(1), "9051"))])
                }
                other => panic!("a watch from {other:?}"),
            },
            _ => {
                // The first list after the restart is cut after its first
                // page; the second is complete. Pod 3 went while the API
                // was away.
                if asked.query("continue").is_some() {
                    return Reply::Hangup;
                }
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    Reply::Json(
                        200,
                        pod_page(&[member(1)], "9040", Some("more"), Some(1)).to_string(),
                    )
                } else {
                    Reply::Json(
                        200,
                        pod_page(&[member(1), member(2)], "9050", None, None).to_string(),
                    )
                }
            }
        }
    })
    .await;
    let cluster = cluster(&api);
    let mut watch = cluster.watch("inst-1", "k8s");

    let WatchStep::Listed(before) = watch.next().await else {
        panic!("no list")
    };
    assert_eq!(before.len(), 3);
    assert!(matches!(watch.next().await, WatchStep::Changed(p) if p.name == "openseat-pod-i-0002"));
    // The API server stops: the watch breaks, and nothing is known. The
    // watch is tried again from the version it has (fewer than three
    // failures in a row).
    phase.store(DOWN, Ordering::SeqCst);
    for _ in 0..2 {
        assert!(matches!(watch.next().await, WatchStep::Unknown(_)));
    }
    assert_eq!(watch.lists(), 1, "a broken watch is not a reason to list");
    // It is back. Everything up to the first complete list is "unknown":
    // no pod is said to be gone, and no cut list is given as the pods.
    let while_down = api.asked().len();
    phase.store(BACK, Ordering::SeqCst);
    let mut unknown = 0;
    let after = loop {
        match watch.next().await {
            WatchStep::Unknown(why) => {
                unknown += 1;
                assert!(unknown < 20, "the list never completes: {why}");
            }
            WatchStep::Listed(pods) => break pods,
            other => panic!("before the list was complete: {other:?}"),
        }
    };
    assert!(unknown >= 1, "the cut list was not reported as unknown");
    // The complete list is what says that pod 3 is gone.
    let names: Vec<&str> = after.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["openseat-pod-i-0001", "openseat-pod-i-0002"]);
    assert_eq!(watch.lists(), 3);
    // And the watch goes on from that list's version.
    assert!(matches!(watch.next().await, WatchStep::Deleted(p) if p.name == "openseat-pod-i-0001"));

    let asked = api.asked();
    let restart = asked
        .iter()
        .enumerate()
        .position(|(i, a)| {
            i >= while_down && is_watch(a) && a.query("resourceVersion").as_deref() == Some("9033")
        })
        .expect("the watch went on from the last version it saw");
    let lists: Vec<usize> = asked
        .iter()
        .enumerate()
        .filter(|(_, a)| !is_watch(a) && a.query("continue").is_none())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(lists.len(), 3);
    assert!(
        lists[1] > restart,
        "the list follows the answer that the version is too old"
    );
    let last = asked.iter().rfind(|a| is_watch(a)).unwrap();
    assert_eq!(last.query("resourceVersion").as_deref(), Some("9050"));
}

#[tokio::test]
async fn a_watch_that_ends_at_its_time_limit_starts_the_count_of_failures_over() {
    let error = || {
        Reply::Lines(vec![
            json!({"type": "ERROR", "object": {"kind": "Status", "status": "Failure", "reason": "InternalError", "message": "etcdserver: request timed out", "code": 500}}).to_string(),
        ])
    };
    let watches = Arc::new(AtomicUsize::new(0));
    let counted = watches.clone();
    let api = Api::plain(move |asked, _| {
        if !is_watch(asked) {
            return Reply::Json(200, pod_page(&[member(1)], "100", None, None).to_string());
        }
        match counted.fetch_add(1, Ordering::SeqCst) {
            // Two failures, a watch that ends as the API ends one at its
            // time limit with nothing in it, and two failures more: never
            // three in a row.
            0 | 1 | 3 | 4 => error(),
            2 => Reply::Lines(Vec::new()),
            _ => Reply::LinesThenSilence(vec![event("MODIFIED", &versioned(member(1), "101"))]),
        }
    })
    .await;
    let cluster = cluster(&api);
    let mut watch = cluster.watch("inst-1", "k8s");
    assert!(matches!(watch.next().await, WatchStep::Listed(_)));
    for _ in 0..4 {
        assert!(matches!(watch.next().await, WatchStep::Unknown(_)));
    }
    assert!(matches!(watch.next().await, WatchStep::Changed(_)));
    assert_eq!(
        watch.lists(),
        1,
        "a clean end between failures is no third failure"
    );
}

#[tokio::test]
async fn a_watch_that_fails_otherwise_is_opened_again_and_after_three_in_a_row_the_pods_are_listed()
{
    let error = || {
        Reply::Lines(vec![
            json!({"type": "ERROR", "object": {"kind": "Status", "status": "Failure", "reason": "InternalError", "message": "etcdserver: request timed out", "code": 500}}).to_string(),
        ])
    };
    let watches = Arc::new(AtomicUsize::new(0));
    let lists = Arc::new(AtomicUsize::new(0));
    let (counted, listed) = (watches.clone(), lists.clone());
    let api = Api::plain(move |asked, _| {
        if !is_watch(asked) {
            let version = if listed.fetch_add(1, Ordering::SeqCst) == 0 {
                "100"
            } else {
                "200"
            };
            return Reply::Json(200, pod_page(&[member(1)], version, None, None).to_string());
        }
        match counted.fetch_add(1, Ordering::SeqCst) {
            // Two failures, then an event: the count starts again.
            0 => error(),
            1 => refusal("the API is not ready"),
            2 => Reply::LinesThenCut(vec![event("MODIFIED", &versioned(member(1), "101"))]),
            // Three in a row, each of another kind.
            3 => Reply::Lines(vec!["this is not an event".to_owned()]),
            4 => error(),
            _ => Reply::LinesThenSilence(vec![event("MODIFIED", &versioned(member(1), "201"))]),
        }
    })
    .await;
    let cluster = cluster(&api);
    let mut watch = cluster.watch("inst-1", "k8s");
    assert!(matches!(watch.next().await, WatchStep::Listed(_)));
    // Fewer than three failures in a row: the watch is opened again from
    // the version it has, and nothing is listed.
    for _ in 0..2 {
        assert!(matches!(watch.next().await, WatchStep::Unknown(_)));
    }
    assert!(matches!(watch.next().await, WatchStep::Changed(_)));
    for _ in 0..3 {
        assert!(matches!(watch.next().await, WatchStep::Unknown(_)));
    }
    assert_eq!(watch.lists(), 1);
    // The third in a row: the pods are listed, and the watch goes on from
    // that list's version.
    assert!(matches!(watch.next().await, WatchStep::Listed(_)));
    assert_eq!(watch.lists(), 2);
    assert!(matches!(watch.next().await, WatchStep::Changed(_)));
    let versions: Vec<String> = api
        .asked()
        .iter()
        .filter(|a| is_watch(a))
        .map(|a| a.query("resourceVersion").unwrap())
        .collect();
    assert_eq!(versions, ["100", "100", "100", "101", "101", "200"]);
}

// ---------------------------------------------------------------------
// The proof that a former Hub pod is gone (piece 6.1-G; C33 (b), C71 (1)).

/// Piece 6.3-C: the address of a Hub replica's pod, for the value of
/// Traefik's cookie, is read by a `get` of the pod the member recorded,
/// and only from that very pod (its UID): a replacement of the same name
/// has no address for the recorded member, and an error is an error.
#[tokio::test]
async fn a_hub_pod_s_address_is_read_only_from_the_pod_recorded() {
    use openseat_exec::remote::succession::{HubPodAddresses, KubeHubPods, MemberPod};
    let api = Api::plain(|asked, _| match asked.path() {
        "/api/v1/namespaces/openseat-hub/pods/openseat-0" => {
            let mut pod = fixture("pod-running.json");
            pod["metadata"]["uid"] = json!("uid-0");
            Reply::Json(200, pod.to_string())
        }
        "/api/v1/namespaces/openseat-hub/pods/openseat-2" => {
            refusal("the Hub's account has no right to read pods there")
        }
        path => no_pod(path),
    })
    .await;
    let pods = KubeHubPods::new(config(&api));
    let recorded = |name: &str, uid: &str| MemberPod {
        member_id: "m-1".to_owned(),
        namespace: "openseat-hub".to_owned(),
        pod_name: name.to_owned(),
        pod_uid: uid.to_owned(),
    };
    assert_eq!(
        pods.address_of(&recorded("openseat-0", "uid-0")).await,
        Ok(Some("198.51.100.17".parse().unwrap()))
    );
    // The pod of that name now is another one: no address for this member.
    assert_eq!(
        pods.address_of(&recorded("openseat-0", "uid-old")).await,
        Ok(None)
    );
    assert_eq!(
        pods.address_of(&recorded("openseat-1", "uid-1")).await,
        Ok(None)
    );
    assert!(
        pods.address_of(&recorded("openseat-2", "uid-2"))
            .await
            .is_err()
    );
}

/// The successor asks for the pod a former member recorded, by its name in
/// the Hub's namespace: it is gone when the API answers "not found" or a
/// pod of that name with another UID (a StatefulSet's replacement); a pod
/// of the recorded UID is there, also while it is being deleted; a refusal
/// or a failure of the API is no answer, never gone.
#[tokio::test]
async fn a_former_hub_pod_is_gone_only_on_the_apis_answer() {
    use openseat_exec::remote::succession::{KubeHubPods, MemberPod, PodSeen, seen};
    let api = Api::plain(|asked, _| match asked.path() {
        "/api/v1/namespaces/openseat-hub/pods/openseat-0" => {
            let mut pod = fixture("pod-running.json");
            pod["metadata"]["name"] = json!("openseat-0");
            pod["metadata"]["namespace"] = json!("openseat-hub");
            pod["metadata"]["uid"] = json!("uid-new");
            Reply::Json(200, pod.to_string())
        }
        "/api/v1/namespaces/openseat-hub/pods/openseat-1" => {
            let mut pod = fixture("pod-running.json");
            pod["metadata"]["uid"] = json!("uid-1");
            pod["metadata"]["deletionTimestamp"] = json!("2026-11-03T10:30:30Z");
            Reply::Json(200, pod.to_string())
        }
        "/api/v1/namespaces/openseat-hub/pods/openseat-2" => {
            refusal("the Hub's account has no right to create pods there")
        }
        "/api/v1/namespaces/openseat-hub/pods/openseat-3" => Reply::Hangup,
        "/api/v1/namespaces/openseat-hub/pods/openseat-4" => {
            let mut pod = fixture("pod-running.json");
            pod["metadata"].as_object_mut().unwrap().remove("uid");
            Reply::Json(200, pod.to_string())
        }
        // [L1] 404s that are not the API's word on the pod: a proxy's
        // page, a Status about another kind, a Status about another pod.
        "/api/v1/namespaces/openseat-hub/pods/openseat-5" => {
            Reply::Json(404, "404 page not found".to_owned())
        }
        "/api/v1/namespaces/openseat-hub/pods/openseat-6" => Reply::Json(
            404,
            json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                   "message": "the server could not find the requested resource",
                   "reason": "NotFound", "details": {}, "code": 404})
            .to_string(),
        ),
        "/api/v1/namespaces/openseat-hub/pods/openseat-7" => no_pod("openseat-8"),
        path => no_pod(path),
    })
    .await;
    let pods = KubeHubPods::new(config(&api));
    let recorded = |name: &str, uid: &str| MemberPod {
        member_id: "m-1".to_owned(),
        namespace: "openseat-hub".to_owned(),
        pod_name: name.to_owned(),
        pod_uid: uid.to_owned(),
    };
    // Replaced: the name is another pod's.
    assert_eq!(
        seen(&pods, &recorded("openseat-0", "uid-old")).await,
        PodSeen::Gone
    );
    // The same pod: there.
    assert_eq!(
        seen(&pods, &recorded("openseat-0", "uid-new")).await,
        PodSeen::Present
    );
    // Being deleted is not gone.
    assert_eq!(
        seen(&pods, &recorded("openseat-1", "uid-1")).await,
        PodSeen::Present
    );
    // No pod of the name.
    assert_eq!(
        seen(&pods, &recorded("openseat-9", "uid-9")).await,
        PodSeen::Gone
    );
    // A refusal, a connection cut, an answer without a UID: unknown.
    // [L1] And a 404 is "gone" only as the API's `Status` that names
    // this pod (reason `NotFound`, details of kind `pods`): a bare 404
    // (a proxy's), one about no kind, one naming another pod: unknown.
    for name in [
        "openseat-2",
        "openseat-3",
        "openseat-4",
        "openseat-5",
        "openseat-6",
        "openseat-7",
    ] {
        assert!(
            matches!(
                seen(&pods, &recorded(name, "uid-x")).await,
                PodSeen::Unknown(_)
            ),
            "{name}"
        );
    }
    // Each was one `get` of the pod, in the row's namespace.
    let asked = api.asked();
    assert!(asked.iter().all(|a| a.method == "GET"));
    assert!(asked.iter().all(|a| {
        a.path()
            .starts_with("/api/v1/namespaces/openseat-hub/pods/")
    }));
}

/// A delete is "deleted already" only on the API's own `Status` about
/// that pod, as a `get` is "gone" (C18): a bare 404 (a proxy's page) or a
/// `Status` about no kind or another pod says nothing of the pod, and the
/// delete fails.
#[tokio::test]
async fn a_delete_counts_a_404_as_deleted_only_on_the_apis_word_about_the_pod() {
    let api = Api::plain(|asked, _| {
        let name = asked
            .path()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        match name.as_str() {
            "gone" => no_pod(asked.path()),
            "proxy" => Reply::Json(404, "404 page not found".to_owned()),
            "no-kind" => Reply::Json(
                404,
                json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                       "message": "the server could not find the requested resource",
                       "reason": "NotFound", "details": {}, "code": 404})
                .to_string(),
            ),
            "other" => no_pod("/api/v1/namespaces/openseat-content/pods/another"),
            _ => Reply::Json(
                200,
                json!({"kind": "Status", "status": "Success"}).to_string(),
            ),
        }
    })
    .await;
    let client = ApiClient::new(config(&api));
    assert!(client.delete_pod("gone", None).await.is_ok());
    assert!(client.delete_pod("there", Some("uid-1")).await.is_ok());
    for name in ["proxy", "no-kind", "other"] {
        assert!(
            client.delete_pod(name, None).await.is_err(),
            "a 404 that is not about `{name}` was taken as deleted"
        );
    }
    assert!(api.asked().iter().all(|a| a.method == "DELETE"));
}

// ---------------------------------------------------------------------
// The gate of `hub.lock` and the deadline of a change (stage 6, 6.4-D;
// C89).

/// A stand-in that takes every connection and never answers.
async fn silent_api() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    (port, task)
}

#[test]
fn only_a_request_that_changes_something_is_a_change() {
    use hyper::Method;
    use openseat_exec::kubernetes::client::mutates;
    assert!(mutates(&Method::POST, PODS));
    assert!(mutates(
        &Method::DELETE,
        &format!("{PODS}/openseat-pod-i-0001")
    ));
    assert!(mutates(
        &Method::PATCH,
        &format!("{PODS}/openseat-pod-i-0001")
    ));
    assert!(mutates(
        &Method::PUT,
        "/api/v1/namespaces/openseat-content/configmaps/x"
    ));
    assert!(!mutates(&Method::GET, PODS));
    // A dry run is admitted and kept nowhere; a review makes nothing.
    assert!(!mutates(&Method::POST, &format!("{PODS}?dryRun=All")));
    assert!(mutates(&Method::POST, &format!("{PODS}?dryRun=None")));
    assert!(!mutates(
        &Method::POST,
        "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews"
    ));
    assert!(!mutates(
        &Method::POST,
        "/apis/authentication.k8s.io/v1/selfsubjectreviews"
    ));
}

#[tokio::test(start_paused = true)]
async fn a_request_that_changes_something_is_cut_at_10_s_and_a_read_keeps_30() {
    let (port, _task) = silent_api().await;
    let client = ApiClient::new(ApiConfig::plain("127.0.0.1", port, "openseat-content"));
    assert_eq!(client.config().mutate_timeout, Duration::from_secs(10));
    assert_eq!(client.config().request_timeout, Duration::from_secs(30));
    let began = tokio::time::Instant::now();
    let created = client.create_pod(&json!({"kind": "Pod"}), false).await;
    assert!(
        matches!(&created, Err(ApiError::Transport(m)) if m.contains("within 10 s")),
        "{created:?}"
    );
    assert_eq!(began.elapsed().as_secs(), 10);
    let began = tokio::time::Instant::now();
    let deleted = client
        .delete_pod("openseat-pod-i-0001", Some("uid-1"))
        .await;
    assert!(deleted.is_err());
    assert_eq!(began.elapsed().as_secs(), 10);
    let began = tokio::time::Instant::now();
    assert!(client.get_pod("openseat-pod-i-0001").await.is_err());
    assert_eq!(began.elapsed().as_secs(), 30);
}

/// A gate over a clock that moves only when told to, confirmed now.
fn fence_now() -> (
    openseat_types::fence::Fence,
    Arc<std::sync::atomic::AtomicU64>,
) {
    let at = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
    let read = Arc::clone(&at);
    let fence = openseat_types::fence::Fence::new(
        "hub.lock",
        Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst))),
    );
    fence.confirmed(fence.now());
    (fence, at)
}

#[tokio::test]
async fn nothing_that_changes_the_cluster_is_sent_once_the_gate_is_shut() {
    let api = Api::plain(|asked, _| {
        if asked.method == "DELETE" {
            Reply::Json(
                200,
                json!({"kind": "Status", "status": "Success"}).to_string(),
            )
        } else {
            Reply::Json(200, fixture_text("pod-running.json"))
        }
    })
    .await;
    let (fence, at) = fence_now();
    let client = ApiClient::new(config(&api)).with_fence(Some(fence));
    client
        .create_pod(&json!({"kind": "Pod"}), false)
        .await
        .unwrap();
    client
        .delete_pod("openseat-pod-i-0001", Some("uid-1"))
        .await
        .unwrap();
    assert_eq!(api.asked().len(), 2);
    // 20 s after the last confirmation was issued: no create, no delete
    // leaves the Hub. A read and a dry run still do.
    at.fetch_add(20_000, Ordering::SeqCst);
    let refused = client.create_pod(&json!({"kind": "Pod"}), false).await;
    assert!(
        matches!(&refused, Err(ApiError::Transport(m)) if m.contains("not sent") && m.contains("hub.lock")),
        "{refused:?}"
    );
    assert!(
        client
            .delete_pod("openseat-pod-i-0001", Some("uid-1"))
            .await
            .is_err()
    );
    assert_eq!(api.asked().len(), 2, "nothing was sent");
    client.get_pod("openseat-pod-i-0001").await.unwrap();
    client
        .create_pod(&json!({"kind": "Pod"}), true)
        .await
        .unwrap();
    let methods: Vec<String> = api.asked().iter().map(|a| a.method.clone()).collect();
    assert_eq!(methods, ["POST", "DELETE", "GET", "POST"]);
    assert!(api.asked()[3].target.contains("dryRun=All"));
}

#[tokio::test(start_paused = true)]
async fn a_change_begun_late_in_the_window_is_cut_to_end_inside_it() {
    let (port, _task) = silent_api().await;
    let (fence, at) = fence_now();
    let client = ApiClient::new(ApiConfig::plain("127.0.0.1", port, "openseat-content"))
        .with_fence(Some(fence));
    // 17 s after the last confirmation was issued, 3 s are left.
    at.fetch_add(17_000, Ordering::SeqCst);
    let began = tokio::time::Instant::now();
    let created = client.create_pod(&json!({"kind": "Pod"}), false).await;
    assert!(
        matches!(&created, Err(ApiError::Transport(m)) if m.contains("within 3 s")),
        "{created:?}"
    );
    assert_eq!(began.elapsed().as_secs(), 3);
}

/// A stand-in that reads what it is sent and never answers, and tells when
/// a connection of it is closed by the client.
async fn watching_api() -> (
    u16,
    tokio::sync::mpsc::UnboundedReceiver<&'static str>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let tell = tell.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => {
                            let _ = tell.send("closed");
                            return;
                        }
                        Ok(_) => {
                            let _ = tell.send("read");
                        }
                    }
                }
            });
        }
    });
    (port, told, task)
}

#[tokio::test]
async fn the_connection_of_a_change_that_timed_out_is_closed_and_not_kept() {
    let (port, mut told, _task) = watching_api().await;
    let mut cfg = ApiConfig::plain("127.0.0.1", port, "openseat-content");
    cfg.mutate_timeout = Duration::from_millis(300);
    let client = ApiClient::new(cfg);
    let created = client.create_pod(&json!({"kind": "Pod"}), false).await;
    assert!(created.is_err(), "{created:?}");
    // The request was written ...
    assert_eq!(told.recv().await, Some("read"));
    // ... and its connection is closed at the time-out, not left to a task
    // that goes on delivering bytes.
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if told.recv().await == Some("closed") {
                return;
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "the connection was left open");
    // A delete is sent on a new connection, none was kept.
    let _ = client
        .delete_pod("openseat-pod-i-0001", Some("uid-1"))
        .await;
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if told.recv().await == Some("closed") {
                return;
            }
        }
    })
    .await;
    assert!(closed.is_ok());
}

/// A connection has a time of its own, 5 s, within the request's: an API
/// whose packets are dropped, and one that takes the connection and never
/// finishes the TLS handshake, end a read and a change after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_is_not_made_ends_a_request_after_its_own_time() {
    let usual = ApiConfig::plain("127.0.0.1", 1, "openseat-content");
    assert_eq!(usual.connect_timeout, Duration::from_secs(5));
    assert_eq!(usual.request_timeout, Duration::from_secs(30));
    let short = Duration::from_secs(1);
    let ends = |began: std::time::Instant| {
        let took = began.elapsed();
        assert!(took >= short && took < Duration::from_secs(4), "{took:?}");
    };

    let hole = Hole::new();
    let client = ApiClient::new(ApiConfig {
        connect_timeout: short,
        ..ApiConfig::plain("127.0.0.1", hole.addr.port(), "openseat-content")
    });
    let began = std::time::Instant::now();
    let read = client.get_pod("openseat-pod-i-0001").await;
    ends(began);
    assert!(
        matches!(&read, Err(ApiError::Transport(m)) if m.contains("no connection within 1 s")),
        "{read:?}"
    );
    let began = std::time::Instant::now();
    let made = client.create_pod(&json!({"kind": "Pod"}), false).await;
    ends(began);
    assert!(
        matches!(&made, Err(ApiError::Transport(m)) if m.contains("no connection within 1 s")),
        "{made:?}"
    );

    // Takes the connection, and says nothing.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (authority, _) = tls_pair();
    let (_keys, cfg) = outside_keys(&authority, silent.local_addr().unwrap().port());
    let client = ApiClient::new(ApiConfig {
        connect_timeout: short,
        ..cfg
    });
    let began = std::time::Instant::now();
    let read = client.get_pod("openseat-pod-i-0001").await;
    ends(began);
    assert!(
        matches!(&read, Err(ApiError::Transport(m)) if m.contains("no TLS handshake within 1 s")),
        "{read:?}"
    );
}

/// An API that is reached and answers late has the request's time, not the
/// connection's: on a new connection, and on the kept one after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_answer_on_a_made_connection_is_waited_for() {
    let (authority, server) = tls_pair();
    let api = Api::tls(server, |_, _| {
        std::thread::sleep(Duration::from_millis(1500));
        Reply::Json(200, fixture_text("pod-running.json"))
    })
    .await;
    let (_keys, cfg) = outside_keys(&authority, api.addr.port());
    let client = ApiClient::new(ApiConfig {
        connect_timeout: Duration::from_millis(500),
        ..cfg
    });
    for _ in 0..2 {
        client
            .get_pod("openseat-pod-i-0001")
            .await
            .unwrap()
            .unwrap();
    }
    let on: Vec<usize> = api.asked().iter().map(|a| a.connection).collect();
    assert_eq!(on, [0, 0], "the second on the kept connection");
}

/// While the Hub starts, the first connection that cannot be made answers
/// every request after it at once; the start over, each request makes its
/// own again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_waits_once_for_an_api_that_is_not_reached() {
    let api = Api::plain(|_, _| Reply::Json(200, fixture_text("pod-running.json"))).await;
    let hole = Hole::new();
    let short = Duration::from_millis(1000);
    let client = ApiClient::new(ApiConfig {
        connect_timeout: short,
        ..ApiConfig::plain("127.0.0.1", hole.addr.port(), "openseat-content")
    });
    client.starting(true);
    let began = std::time::Instant::now();
    client.get_pod("openseat-pod-i-0001").await.unwrap_err();
    assert!(began.elapsed() >= short);
    let way = hole.open_to(api.addr).await;
    let began = std::time::Instant::now();
    for _ in 0..5 {
        let read = client.get_pod("openseat-pod-i-0001").await;
        assert!(
            matches!(&read, Err(ApiError::Transport(m))
                if m.contains("no connection within") && m.contains("until this Hub has started")),
            "{read:?}"
        );
        let made = client.create_pod(&json!({"kind": "Pod"}), false).await;
        assert!(matches!(made, Err(ApiError::Transport(_))), "{made:?}");
    }
    assert!(began.elapsed() < Duration::from_millis(500));
    assert!(api.asked().is_empty());
    client.starting(false);
    client
        .get_pod("openseat-pod-i-0001")
        .await
        .unwrap()
        .unwrap();
    way.abort();
}

/// A connection that is refused at once costs a start no wait, so the next
/// request of the start asks again: a blip is not kept for the whole of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_asks_again_after_a_connection_refused_at_once() {
    let api = Api::plain(|_, _| Reply::Json(200, fixture_text("pod-running.json"))).await;
    let refusing = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = refusing.local_addr().unwrap();
    drop(refusing);
    let client = ApiClient::new(ApiConfig::plain(
        "127.0.0.1",
        addr.port(),
        "openseat-content",
    ));
    client.starting(true);
    let refused = client.get_pod("openseat-pod-i-0001").await;
    assert!(
        matches!(&refused, Err(ApiError::Transport(_))),
        "{refused:?}"
    );
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let to = api.addr;
    let way = tokio::spawn(async move {
        let (mut from, _) = listener.accept().await.unwrap();
        let mut on = tokio::net::TcpStream::connect(to).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut from, &mut on).await;
    });
    client
        .get_pod("openseat-pod-i-0001")
        .await
        .unwrap()
        .unwrap();
    way.abort();
}
