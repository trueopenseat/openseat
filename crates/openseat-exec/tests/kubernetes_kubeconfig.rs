//! A Hub outside the cluster that reaches the API by a kubeconfig (stage
//! 6, C98, piece 6.4-I): each credential form of a recorded kubeconfig, the
//! context, the file's own checks, and credential plug-ins that answer,
//! hang, fail, leak, end or want a person.

#[path = "support/kube.rs"]
mod kube;
#[path = "support/kube_api.rs"]
mod kube_api;

use base64::Engine as _;
use kube::fixture_text;
use kube_api::{Api, Reply, tls_pair};
use openseat_exec::kubernetes::client::{ApiClient, ApiConfig, ApiError};
use openseat_exec::kubernetes::kubeconfig;
use openseat_types::config::KubernetesKubeconfig;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const POD: &str = "openseat-pod-i-0001";

fn running(_: &kube_api::Asked, _: usize) -> Reply {
    Reply::Json(200, fixture_text("pod-running.json"))
}

fn recorded(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/kubernetes/kubeconfig")
            .join(name),
    )
    .unwrap()
}

fn b64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// Writes `text` to `dir/name` with `mode`.
fn write(dir: &Path, name: &str, text: &str, mode: u32) -> PathBuf {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

/// The kubeconfig `name` with its marks filled, written as `kubeconfig`
/// in `dir`, of mode 0600; the configuration of a client for it.
fn kubeconfig_of(dir: &Path, text: &str, context: Option<&str>) -> ApiConfig {
    write(dir, "kubeconfig", text, 0o600);
    ApiConfig::kubeconfig(
        &KubernetesKubeconfig {
            file: dir.join("kubeconfig"),
            context: context.map(str::to_owned),
        },
        "openseat-content",
    )
    .unwrap()
}

fn fill(text: &str, marks: &[(&str, &str)]) -> String {
    let mut text = text.to_owned();
    for (mark, value) in marks {
        text = text.replace(mark, value);
    }
    text
}

/// A JWT-shaped token whose claims end at `exp` (its signature is not
/// judged).
fn jwt(exp: i64) -> String {
    let url = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{}.{}.c2ln",
        url.encode(r#"{"alg":"RS256"}"#),
        url.encode(format!(r#"{{"exp":{exp}}}"#))
    )
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn rfc3339(secs: i64) -> String {
    // `utc_text` writes `YYYY-MM-DD HH:MM:SS UTC`.
    let text = openseat_exec::kubernetes::client::utc_text(secs);
    format!("{}T{}Z", &text[..10], &text[11..19])
}

/// A plug-in script in `dir` that answers with `body` (a shell
/// here-document, `$n` the number of this run) and counts its runs in
/// `dir/runs`.
fn plugin(dir: &Path, name: &str, body: &str) -> PathBuf {
    let script = format!(
        "#!/bin/sh\necho run >> '{runs}'\nn=$(wc -l < '{runs}' | tr -d ' ')\n{body}\n",
        runs = dir.join("runs").display()
    );
    write(dir, name, &script, 0o700)
}

fn runs(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("runs"))
        .map(|t| t.lines().count())
        .unwrap_or(0)
}

/// A plug-in answering a token `exec-token-<run>` of `version`, ending at
/// `end` where given.
fn token_plugin(dir: &Path, version: &str, end: Option<i64>) -> PathBuf {
    let expiry = end
        .map(|e| format!(",\"expirationTimestamp\":\"{}\"", rfc3339(e)))
        .unwrap_or_default();
    plugin(
        dir,
        "plugin.sh",
        &format!(
            "cat <<EOF\n{{\"apiVersion\":\"{version}\",\"kind\":\"ExecCredential\",\
             \"status\":{{\"token\":\"exec-token-$n\"{expiry}}}}}\nEOF"
        ),
    )
}

fn exec_kubeconfig(ca: &str, port: u16, command: &Path) -> String {
    fill(
        &recorded("exec-v1beta1.yaml"),
        &[
            ("@CA_DATA@", &b64(ca)),
            ("@SERVER@", &format!("https://127.0.0.1:{port}")),
            ("@PLUGIN@", &command.display().to_string()),
        ],
    )
}

fn bearer(asked: &kube_api::Asked) -> Option<&str> {
    asked
        .headers
        .get("authorization")
        .and_then(|h| h.strip_prefix("Bearer "))
}

// ---------------------------------------------------------------------
// Each credential form.

/// [6.4-I] A recorded kubeconfig with a token in it: the current context's
/// server and authority, the token sent over the checked connection; the
/// context's namespace is not used (the entry's is).
#[tokio::test]
async fn a_recorded_kubeconfig_with_a_token_reaches_the_api() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, running).await;
    let dir = tempfile::tempdir().unwrap();
    let text = fill(
        &recorded("token.yaml"),
        &[
            ("@CA_DATA@", &b64(&ca)),
            (
                "@SERVER@",
                &format!("https://127.0.0.1:{}", api.addr.port()),
            ),
            ("@OTHER_SERVER@", "https://192.0.2.20:6443"),
            ("@TOKEN@", "kubeconfig-token"),
        ],
    );
    let cfg = kubeconfig_of(dir.path(), &text, None);
    assert!(cfg.outside);
    assert_eq!(cfg.namespace, "openseat-content");
    let client = ApiClient::new(cfg);
    client.get_pod(POD).await.unwrap().unwrap();
    let asked = api.asked();
    assert_eq!(bearer(&asked[0]), Some("kubeconfig-token"));
    assert!(
        asked[0]
            .path()
            .starts_with("/api/v1/namespaces/openseat-content/")
    );
    let seen = client.credential_seen().await.unwrap().unwrap();
    assert_eq!(seen.context, "hub-outside");
    assert_eq!(seen.kind, "a token in the kubeconfig");
    assert_eq!(seen.end, Ok(None));
}

/// [6.4-I] A token file named by the kubeconfig, relative to its
/// directory, is read at each request and judged as the token file of
/// C83: a renewed token is sent next, a widened file sends nothing.
#[tokio::test]
async fn a_token_file_of_a_kubeconfig_is_read_at_each_request_and_judged() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, running).await;
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "kubernetes-ca.crt", &ca, 0o644);
    let end = now() + 30 * 86_400;
    write(dir.path(), "kubernetes-token", &jwt(end), 0o600);
    let text = fill(
        &recorded("token-file.yaml"),
        &[(
            "@SERVER@",
            &format!("https://127.0.0.1:{}", api.addr.port()),
        )],
    );
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    client.get_pod(POD).await.unwrap();
    let seen = client.credential_seen().await.unwrap().unwrap();
    assert_eq!(seen.end, Ok(Some(end)));
    assert!(seen.kind.starts_with("a token file"), "{}", seen.kind);
    write(dir.path(), "kubernetes-token.new", "token-two", 0o600);
    std::fs::rename(
        dir.path().join("kubernetes-token.new"),
        dir.path().join("kubernetes-token"),
    )
    .unwrap();
    client.get_pod(POD).await.unwrap();
    assert_eq!(bearer(&api.asked()[1]), Some("token-two"));
    std::fs::set_permissions(
        dir.path().join("kubernetes-token"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!("a widened token file was used");
    };
    assert!(
        why.contains("kubernetes-token") && why.contains("0600"),
        "{why}"
    );
    assert_eq!(api.asked().len(), 2, "nothing was sent");
}

/// [6.4-I] A k3s-style kubeconfig with the client certificate and its key
/// inline: the certificate is presented, no token is sent, and its end is
/// the certificate's `notAfter`.
#[tokio::test]
async fn a_client_certificate_in_the_kubeconfig_is_presented() {
    let clients = ClientAuthority::new();
    let (ca, server) = clients.server();
    let api = Api::tls(server, running).await;
    let (cert, key, der) = clients.issue("system:serviceaccount:openseat:hub", 3);
    let dir = tempfile::tempdir().unwrap();
    let text = fill(
        &recorded("client-certificate-data.yaml"),
        &[
            ("@CA_DATA@", &b64(&ca)),
            (
                "@SERVER@",
                &format!("https://127.0.0.1:{}", api.addr.port()),
            ),
            ("@CERT_DATA@", &b64(&cert)),
            ("@KEY_DATA@", &b64(&key)),
        ],
    );
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    client.get_pod(POD).await.unwrap();
    let asked = api.asked();
    assert_eq!(asked[0].client_cert.as_deref(), Some(der.as_slice()));
    assert!(!asked[0].headers.contains_key("authorization"));
    let seen = client.credential_seen().await.unwrap().unwrap();
    assert_eq!(seen.kind, "a client certificate");
    let end = seen.end.unwrap().unwrap();
    assert!((end - (now() + 3 * 86_400)).abs() < 120, "{end}");
}

/// [6.4-I] A kubeadm-style kubeconfig naming the authority, the
/// certificate and the key by files relative to its directory; the key
/// file is judged as the token file is: a key readable by others is not
/// used, and nothing is sent.
#[tokio::test]
async fn client_certificate_files_are_read_and_the_key_file_is_judged() {
    let clients = ClientAuthority::new();
    let (ca, server) = clients.server();
    let api = Api::tls(server, running).await;
    let (cert, key, der) = clients.issue("openseat-hub", 30);
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "pki/ca.crt", &ca, 0o644);
    write(dir.path(), "pki/openseat-hub.crt", &cert, 0o644);
    write(dir.path(), "pki/openseat-hub.key", &key, 0o600);
    let text = fill(
        &recorded("client-certificate-files.yaml"),
        &[(
            "@SERVER@",
            &format!("https://127.0.0.1:{}", api.addr.port()),
        )],
    );
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    client.get_pod(POD).await.unwrap();
    assert_eq!(api.asked()[0].client_cert.as_deref(), Some(der.as_slice()));
    std::fs::set_permissions(
        dir.path().join("pki/openseat-hub.key"),
        std::fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    // A new connection reads the key again: a kept one is not used for
    // a request that is not safe to send twice.
    let answer = client
        .create_pod(&serde_json::json!({"kind": "Pod"}), true)
        .await;
    let Err(ApiError::Transport(why)) = answer else {
        panic!("a key readable by others was used: {answer:?}");
    };
    assert!(
        why.contains("openseat-hub.key") && why.contains("0600"),
        "{why}"
    );
    assert_eq!(api.asked().len(), 1, "nothing was sent");
}

/// [6.4-I] An `aws eks`-style plug-in of `v1beta1`: run as the Hub's user,
/// its token sent, and kept until its end less the margin; its env list,
/// `PATH`, `HOME` and `KUBERNETES_EXEC_INFO` (not interactive) are all of
/// its environment.
#[tokio::test]
async fn an_exec_plugin_gives_a_token_that_is_kept_until_its_end() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, running).await;
    let dir = tempfile::tempdir().unwrap();
    let end = now() + 3600;
    let expiry = format!(",\"expirationTimestamp\":\"{}\"", rfc3339(end));
    let command = plugin(
        dir.path(),
        "plugin.sh",
        &format!(
            "env > '{env}'\ncat <<EOF\n{{\"apiVersion\":\"client.authentication.k8s.io/v1beta1\",\
             \"kind\":\"ExecCredential\",\"status\":{{\"token\":\"exec-token-$n\"{expiry}}}}}\nEOF",
            env = dir.path().join("env").display()
        ),
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    for _ in 0..3 {
        client.get_pod(POD).await.unwrap();
    }
    assert_eq!(runs(dir.path()), 1, "the credential was kept");
    for asked in api.asked() {
        assert_eq!(bearer(&asked), Some("exec-token-1"));
    }
    let env = std::fs::read_to_string(dir.path().join("env")).unwrap();
    let names: Vec<&str> = env
        .lines()
        .filter_map(|l| l.split_once('=').map(|(n, _)| n))
        // What the shell itself sets.
        .filter(|n| !matches!(*n, "PWD" | "SHLVL" | "_" | "OLDPWD"))
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    let mut want = vec!["AWS_PROFILE", "KUBERNETES_EXEC_INFO", "PATH"];
    if std::env::var_os("HOME").is_some() {
        want.push("HOME");
    }
    want.sort_unstable();
    assert_eq!(sorted, want, "{env}");
    assert!(env.contains("AWS_PROFILE=openseat-hub"));
    let info = env
        .lines()
        .find_map(|l| l.strip_prefix("KUBERNETES_EXEC_INFO="))
        .unwrap();
    let info: serde_json::Value = serde_json::from_str(info).unwrap();
    assert_eq!(info["spec"]["interactive"], false);
    assert_eq!(info["apiVersion"], "client.authentication.k8s.io/v1beta1");
    assert!(info["spec"].get("cluster").is_none());
    let seen = client.credential_seen().await.unwrap().unwrap();
    assert_eq!(seen.end, Ok(Some(end)));
    assert_eq!(seen.exec_ran, Some(true));
    assert!(seen.kind.contains("credential plug-in"), "{}", seen.kind);
}

/// [6.4-I] A `gke-gcloud-auth-plugin`-style plug-in of `v1` with
/// `provideClusterInfo` gets the cluster's server and authority, and
/// `tls-server-name` is the name the API's certificate is checked for.
/// Its client certificate is presented.
#[tokio::test]
async fn an_exec_plugin_of_v1_gives_a_client_certificate_with_the_cluster_info() {
    let clients = ClientAuthority::new();
    let (ca, server) = clients.server();
    let api = Api::tls(server, running).await;
    let (cert, key, der) = clients.issue("openseat-hub", 1);
    let dir = tempfile::tempdir().unwrap();
    let answer = serde_json::json!({
        "apiVersion": "client.authentication.k8s.io/v1",
        "kind": "ExecCredential",
        "status": {"clientCertificateData": cert, "clientKeyData": key},
    });
    write(dir.path(), "answer.json", &answer.to_string(), 0o600);
    let command = plugin(
        dir.path(),
        "plugin.sh",
        &format!(
            "printf '%s' \"$KUBERNETES_EXEC_INFO\" > '{info}'\ncat '{answer}'",
            info = dir.path().join("info").display(),
            answer = dir.path().join("answer.json").display()
        ),
    );
    let text = fill(
        &recorded("exec-v1.yaml"),
        &[
            ("@CA_DATA@", &b64(&ca)),
            (
                "@SERVER@",
                &format!("https://127.0.0.1:{}", api.addr.port()),
            ),
            ("@TLS_NAME@", "127.0.0.1"),
            ("@PLUGIN@", &command.display().to_string()),
        ],
    );
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    client.get_pod(POD).await.unwrap();
    assert_eq!(api.asked()[0].client_cert.as_deref(), Some(der.as_slice()));
    let info: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("info")).unwrap()).unwrap();
    let cluster = &info["spec"]["cluster"];
    assert_eq!(
        cluster["server"],
        format!("https://127.0.0.1:{}", api.addr.port())
    );
    assert_eq!(cluster["certificate-authority-data"], b64(&ca));
    assert_eq!(cluster["tls-server-name"], "127.0.0.1");
    // A name the API's certificate does not hold is refused.
    let wrong = text.replace(
        "tls-server-name: 127.0.0.1",
        "tls-server-name: api.cluster.example",
    );
    let client = ApiClient::new(kubeconfig_of(dir.path(), &wrong, None));
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!("a certificate for another name was taken");
    };
    assert!(why.contains("certificate"), "{why}");
}

// ---------------------------------------------------------------------
// The plug-in's run and its credential's life.

/// [6.4-I] A credential that ends within the margin when issued is used
/// until its end, not run for at every request; one with no end is kept until the API answers `401`, which
/// runs the plug-in again for the next request; one that has already
/// ended is not used, and nothing is sent.
#[tokio::test]
async fn a_credential_is_run_for_again_near_its_end_on_a_401_and_never_used_ended() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, |asked, _| {
        if bearer(asked) == Some("exec-token-2") {
            Reply::Json(
                401,
                r#"{"kind":"Status","reason":"Unauthorized","message":"Unauthorized"}"#.into(),
            )
        } else {
            Reply::Json(200, fixture_text("pod-running.json"))
        }
    })
    .await;

    // Inside the margin when issued: used until its end (with a floor of
    // ten seconds), not run for at every request.
    let dir = tempfile::tempdir().unwrap();
    let command = token_plugin(
        dir.path(),
        "client.authentication.k8s.io/v1beta1",
        Some(now() + 30),
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    client.get_pod(POD).await.unwrap();
    client.get_pod(POD).await.unwrap();
    client.get_pod(POD).await.unwrap();
    assert_eq!(
        runs(dir.path()),
        1,
        "a credential inside the margin is kept"
    );

    // No end: kept until a 401.
    let dir = tempfile::tempdir().unwrap();
    let command = token_plugin(dir.path(), "client.authentication.k8s.io/v1beta1", None);
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    client.get_pod(POD).await.unwrap();
    client.get_pod(POD).await.unwrap();
    assert_eq!(runs(dir.path()), 1, "kept without an end");
    // The next run gives exec-token-2, which the API refuses.
    std::fs::write(dir.path().join("runs"), "run\n").unwrap();
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    let refused = client.get_pod(POD).await;
    assert!(
        matches!(&refused, Err(ApiError::Refused { status: 401, .. })),
        "{refused:?}"
    );
    assert_eq!(runs(dir.path()), 2);
    client.get_pod(POD).await.unwrap();
    assert_eq!(runs(dir.path()), 3, "a 401 runs the plug-in again");
    assert_eq!(bearer(api.asked().last().unwrap()), Some("exec-token-3"));

    // Ended: nothing is sent.
    let dir = tempfile::tempdir().unwrap();
    let command = token_plugin(
        dir.path(),
        "client.authentication.k8s.io/v1beta1",
        Some(now() - 10),
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let before = api.asked().len();
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!("an ended credential was used");
    };
    assert!(
        why.contains("ended at") && why.contains("nothing is sent"),
        "{why}"
    );
    assert_eq!(api.asked().len(), before, "nothing was sent");
}

/// [6.4-I] A plug-in that hangs is stopped at its time limit, its process
/// group with it; one that waits for a person reads a closed input and
/// does not hold the request; nothing is sent.
#[tokio::test]
async fn a_plugin_that_hangs_or_waits_for_a_person_is_stopped_and_sends_nothing() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, running).await;
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("child.pid");
    let command = plugin(
        dir.path(),
        "plugin.sh",
        &format!("sleep 300 &\necho $! > '{}'\nwait", pid_file.display()),
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let client = ApiClient::with_plugin_timeout(
        kubeconfig_of(dir.path(), &text, None),
        Duration::from_secs(1),
    );
    let started = Instant::now();
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!("a hanging plug-in gave a credential");
    };
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(why.contains("did not answer within 1 s"), "{why}");
    // The plug-in's own child was stopped with it.
    let child: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut gone = false;
    for _ in 0..50 {
        let stat = std::fs::read_to_string(format!("/proc/{child}/stat")).unwrap_or_default();
        if stat.is_empty() || stat.split(' ').nth(2) == Some("Z") {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(gone, "the plug-in's child still runs");

    // A plug-in that asks a person: its input is closed.
    let dir = tempfile::tempdir().unwrap();
    let command = plugin(
        dir.path(),
        "plugin.sh",
        "printf 'Password: ' >&2\nread answer || { echo 'no terminal' >&2; exit 1; }\necho \"$answer\"",
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    let started = Instant::now();
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!("an interactive plug-in gave a credential");
    };
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(why.contains("failed") && why.contains("terminal"), "{why}");
    assert!(api.asked().is_empty(), "nothing was sent");
}

/// [6.4-I] A request dropped while the plug-in runs stops the plug-in's
/// whole process group, and counts as a failure: the next request has the
/// same pause as after one, and does not run it again at once. After a
/// run that succeeded, what the plug-in left behind is stopped too.
#[tokio::test]
async fn a_cancelled_run_kills_the_group_and_is_a_failure_and_a_good_run_leaves_nothing() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, running).await;
    let gone = |pid_file: &Path| {
        let child: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        for _ in 0..50 {
            let stat = std::fs::read_to_string(format!("/proc/{child}/stat")).unwrap_or_default();
            if stat.is_empty() || stat.split(' ').nth(2) == Some("Z") {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    };
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("child.pid");
    let command = plugin(
        dir.path(),
        "plugin.sh",
        &format!("sleep 300 &\necho $! > '{}'\nwait", pid_file.display()),
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    tokio::time::timeout(Duration::from_millis(1500), client.get_pod(POD))
        .await
        .unwrap_err();
    assert!(gone(&pid_file), "the plug-in's child outlived its request");
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!("a cancelled run gave a credential");
    };
    assert!(why.contains("cancelled"), "{why}");
    assert_eq!(runs(dir.path()), 1, "not run again at once");
    let seen = client.credential_seen().await.unwrap().unwrap();
    assert!(seen.exec_error.is_some_and(|e| e.contains("cancelled")));

    // A run that succeeded, whose plug-in left a child behind.
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("child.pid");
    let command = plugin(
        dir.path(),
        "plugin.sh",
        &format!(
            "sleep 300 >/dev/null 2>&1 &\necho $! > '{}'\ncat <<EOF\n{{\"apiVersion\":\
             \"client.authentication.k8s.io/v1beta1\",\"kind\":\"ExecCredential\",\
             \"status\":{{\"token\":\"exec-token-$n\"}}}}\nEOF",
            pid_file.display()
        ),
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    client.get_pod(POD).await.unwrap();
    assert!(gone(&pid_file), "a child of a good run was left running");
}

/// [6.4-I] One plug-in user shared by two contexts of two clusters: after
/// the current context is switched the plug-in is run again, and the
/// second cluster is never sent the first's credential. What `admin
/// status` and `check` know of a plug-in follows the context that is
/// current, not the file.
#[tokio::test]
async fn a_switch_to_another_cluster_runs_the_shared_plugin_again() {
    let (ca, server) = tls_pair();
    let first = Api::tls(server.clone(), running).await;
    let second = Api::tls(server, running).await;
    let dir = tempfile::tempdir().unwrap();
    let end = now() + 3600;
    let command = token_plugin(
        dir.path(),
        "client.authentication.k8s.io/v1beta1",
        Some(end),
    );
    let text = format!(
        "apiVersion: v1\nkind: Config\nclusters:\n\
         - name: a\n  cluster:\n    server: https://127.0.0.1:{}\n    certificate-authority-data: {}\n\
         - name: b\n  cluster:\n    server: https://127.0.0.1:{}\n    certificate-authority-data: {}\n\
         contexts:\n- name: ca\n  context: {{cluster: a, user: shared}}\n\
         - name: cb\n  context: {{cluster: b, user: shared}}\n\
         current-context: ca\nusers:\n- name: shared\n  user:\n    exec:\n      \
         apiVersion: client.authentication.k8s.io/v1beta1\n      command: {}\n",
        first.addr.port(),
        b64(&ca),
        second.addr.port(),
        b64(&ca),
        command.display()
    );
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    client.get_pod(POD).await.unwrap();
    client.get_pod(POD).await.unwrap();
    assert_eq!(runs(dir.path()), 1);
    let file = dir.path().join("kubeconfig");
    let a = kubeconfig::seen_in_file(&file, None).unwrap();
    assert_eq!(
        (a.context.as_str(), a.exec_ran, a.end),
        ("ca", Some(true), Ok(Some(end)))
    );

    write(
        dir.path(),
        "kubeconfig.new",
        &text.replace("current-context: ca", "current-context: cb"),
        0o600,
    );
    std::fs::rename(dir.path().join("kubeconfig.new"), &file).unwrap();
    // Before a request: the other context's plug-in has not run, and the
    // first's end is not shown for it.
    let b = kubeconfig::seen_in_file(&file, None).unwrap();
    assert_eq!((b.context.as_str(), b.exec_ran), ("cb", Some(false)));
    let live = client.credential_seen().await.unwrap().unwrap();
    assert_eq!((live.context.as_str(), live.exec_ran), ("cb", Some(false)));

    client.get_pod(POD).await.unwrap();
    assert_eq!(
        runs(dir.path()),
        2,
        "the plug-in ran again for the new cluster"
    );
    for asked in second.asked() {
        assert_eq!(bearer(&asked), Some("exec-token-2"));
    }
    for asked in first.asked() {
        assert_eq!(bearer(&asked), Some("exec-token-1"));
    }
    assert_eq!((first.asked().len(), second.asked().len()), (2, 1));
    let b = kubeconfig::seen_in_file(&file, None).unwrap();
    assert_eq!((b.context.as_str(), b.exec_ran), ("cb", Some(true)));
}

/// [6.4-I] The API address that is probed (C47) is the kubeconfig's as it
/// is now: a changed `server` is the one probed.
#[tokio::test]
async fn the_probed_api_address_follows_the_kubeconfig() {
    use openseat_exec::kubernetes::protect::{Facts, KubeFacts};
    let dir = tempfile::tempdir().unwrap();
    let text = fill(
        &recorded("token.yaml"),
        &[
            ("@CA_DATA@", &b64("unused")),
            ("@SERVER@", "https://192.0.2.20:6443"),
            ("@OTHER_SERVER@", "https://192.0.2.21:6444"),
            ("@TOKEN@", "t"),
        ],
    );
    let client = Arc::new(ApiClient::new(kubeconfig_of(dir.path(), &text, None)));
    let layout = openseat_types::paths::Layout::new(kube::DATA, "/run/openseat");
    let facts = KubeFacts::new(client, kube::settings(), layout);
    assert_eq!(facts.api_server(), Some("192.0.2.20:6443".parse().unwrap()));
    let switched = text.replace("current-context: hub-outside", "current-context: other");
    write(dir.path(), "kubeconfig.new", &switched, 0o600);
    std::fs::rename(
        dir.path().join("kubeconfig.new"),
        dir.path().join("kubeconfig"),
    )
    .unwrap();
    assert_eq!(facts.api_server(), Some("192.0.2.21:6444".parse().unwrap()));
}

/// [6.4-I] A plug-in that fails and writes secrets on its standard error:
/// the error quotes it bounded and redacted, and nothing is sent. One that
/// succeeds is never quoted, and its output is never in an error.
#[tokio::test]
async fn a_plugin_that_fails_with_a_secret_on_its_error_is_quoted_redacted() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, running).await;
    let dir = tempfile::tempdir().unwrap();
    let secret_jwt = jwt(now() + 3600);
    let command = plugin(
        dir.path(),
        "plugin.sh",
        &format!(
            "echo 'refreshing failed: token={secret_jwt}' >&2\n\
             echo 'password: hunter2-secret' >&2\n\
             echo 'aws_secret_access_key wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY' >&2\n\
             head -c 20000 /dev/zero | tr '\\0' 'x' >&2\n\
             echo '{{\"status\":{{\"token\":\"stdout-secret-value\"}}}}'\nexit 3"
        ),
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!("a failing plug-in gave a credential");
    };
    for secret in [
        secret_jwt.as_str(),
        "hunter2-secret",
        "wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY",
        "stdout-secret-value",
    ] {
        assert!(!why.contains(secret), "{secret} in: {why}");
    }
    assert!(
        why.contains("refreshing failed") && why.contains("exit status: 3"),
        "{why}"
    );
    assert!(why.len() < 1200, "bounded: {} bytes", why.len());
    assert!(api.asked().is_empty());
    // Not run again at once: the next request has the same answer.
    let Err(ApiError::Transport(again)) = client.get_pod(POD).await else {
        panic!();
    };
    assert_eq!(again, why);
    assert_eq!(runs(dir.path()), 1);

    // Output that is not an answer is not quoted.
    let dir = tempfile::tempdir().unwrap();
    let command = plugin(
        dir.path(),
        "plugin.sh",
        "echo 'not-json stdout-secret-value'",
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!();
    };
    assert!(!why.contains("stdout-secret-value"), "{why}");
    assert!(why.contains("not JSON"), "{why}");
}

// ---------------------------------------------------------------------
// The file.

/// [6.4-I] The context is the named one, or the file's current one; a
/// switch of `current-context` in the file is followed from the next
/// request, to the other cluster with the other user's token.
#[tokio::test]
async fn the_context_is_named_or_current_and_a_switch_is_followed() {
    let (ca, server) = tls_pair();
    let first = Api::tls(server.clone(), running).await;
    let second = Api::tls(server, running).await;
    let dir = tempfile::tempdir().unwrap();
    let text = fill(
        &recorded("token.yaml"),
        &[
            ("@CA_DATA@", &b64(&ca)),
            (
                "@SERVER@",
                &format!("https://127.0.0.1:{}", first.addr.port()),
            ),
            (
                "@OTHER_SERVER@",
                &format!("https://127.0.0.1:{}", second.addr.port()),
            ),
            ("@TOKEN@", "first-token"),
        ],
    );
    let current = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    current.get_pod(POD).await.unwrap();
    let named_dir = tempfile::tempdir().unwrap();
    let named = ApiClient::new(kubeconfig_of(named_dir.path(), &text, Some("other")));
    named.get_pod(POD).await.unwrap();
    assert_eq!(first.asked().len(), 1);
    assert_eq!(bearer(&second.asked()[0]), Some("other-token"));

    // The operator switches the current context: renamed into place.
    let switched = text.replace("current-context: hub-outside", "current-context: other");
    write(dir.path(), "kubeconfig.new", &switched, 0o600);
    std::fs::rename(
        dir.path().join("kubeconfig.new"),
        dir.path().join("kubeconfig"),
    )
    .unwrap();
    current.get_pod(POD).await.unwrap();
    assert_eq!(
        first.asked().len(),
        1,
        "the first cluster is not asked again"
    );
    assert_eq!(bearer(&second.asked()[1]), Some("other-token"));
    let seen = current.credential_seen().await.unwrap().unwrap();
    assert_eq!(seen.context, "other");

    // A context the file does not have refuses the start.
    write(dir.path(), "kubeconfig", &text, 0o600);
    let missing = ApiConfig::kubeconfig(
        &KubernetesKubeconfig {
            file: dir.path().join("kubeconfig"),
            context: Some("absent".into()),
        },
        "openseat-content",
    )
    .unwrap_err();
    assert!(missing.contains("absent"), "{missing}");
}

/// [6.4-I] The kubeconfig is judged at the start and at every request as
/// the token file is: a symbolic link, a mode wider than 0600 and a
/// change to one between two requests each send nothing; narrowed again,
/// the next request goes.
#[tokio::test]
async fn a_kubeconfig_that_is_a_link_or_too_open_sends_nothing() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, running).await;
    let dir = tempfile::tempdir().unwrap();
    let text = fill(
        &recorded("token.yaml"),
        &[
            ("@CA_DATA@", &b64(&ca)),
            (
                "@SERVER@",
                &format!("https://127.0.0.1:{}", api.addr.port()),
            ),
            ("@OTHER_SERVER@", "https://192.0.2.20:6443"),
            ("@TOKEN@", "kubeconfig-token"),
        ],
    );
    let at_start = |dir: &Path| {
        ApiConfig::kubeconfig(
            &KubernetesKubeconfig {
                file: dir.join("kubeconfig"),
                context: None,
            },
            "openseat-content",
        )
    };
    // A link to a good file.
    write(dir.path(), "real", &text, 0o600);
    std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("kubeconfig")).unwrap();
    let why = at_start(dir.path()).unwrap_err();
    assert!(why.contains("symbolic link"), "{why}");
    std::fs::remove_file(dir.path().join("kubeconfig")).unwrap();
    for mode in [0o640, 0o604, 0o644] {
        write(dir.path(), "kubeconfig", &text, mode);
        let why = at_start(dir.path()).unwrap_err();
        assert!(
            why.contains("0600") && why.contains("kubeconfig"),
            "{mode:o}: {why}"
        );
    }
    // Good at the start; widened between two requests.
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None));
    client.get_pod(POD).await.unwrap();
    std::fs::set_permissions(
        dir.path().join("kubeconfig"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!("a widened kubeconfig was used");
    };
    assert!(
        why.contains("0600") && why.contains("nothing is sent"),
        "{why}"
    );
    assert_eq!(
        openseat_exec::kubernetes::mapping::api_reason(&ApiError::Transport(why)),
        "backend.runtime_unavailable"
    );
    // Replaced by a link between two requests.
    std::fs::remove_file(dir.path().join("kubeconfig")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("kubeconfig")).unwrap();
    let Err(ApiError::Transport(why)) = client.get_pod(POD).await else {
        panic!("a kubeconfig replaced by a link was used");
    };
    assert!(why.contains("symbolic link"), "{why}");
    assert_eq!(api.asked().len(), 1, "nothing more was sent");
    std::fs::remove_file(dir.path().join("kubeconfig")).unwrap();
    write(dir.path(), "kubeconfig", &text, 0o600);
    client.get_pod(POD).await.unwrap();
    assert_eq!(api.asked().len(), 2);
}

/// [6.4-I] What the start refuses in a kubeconfig, each with its reason:
/// a plug-in that is interactive, `insecure-skip-tls-verify`, an
/// auth-provider, a proxy.
#[test]
fn a_kubeconfig_the_hub_would_not_use_refuses_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let text = exec_kubeconfig("unused", 6443, Path::new("plugin.sh"));
    for (change, said) in [
        (
            text.replace("interactiveMode: IfAvailable", "interactiveMode: Always"),
            "interactiveMode: Always",
        ),
        (
            text.replace(
                "    server: https",
                "    insecure-skip-tls-verify: true\n    server: https",
            ),
            "insecure-skip-tls-verify",
        ),
        (
            text.replace(
                "    server: https",
                "    proxy-url: http://192.0.2.30:3128\n    server: https",
            ),
            "proxy-url",
        ),
    ] {
        write(dir.path(), "kubeconfig", &change, 0o600);
        let why = ApiConfig::kubeconfig(
            &KubernetesKubeconfig {
                file: dir.path().join("kubeconfig"),
                context: None,
            },
            "openseat-content",
        )
        .unwrap_err();
        assert!(why.contains(said) && why.contains("refused"), "{why}");
    }
    let provider = fill(
        &recorded("token.yaml"),
        &[
            ("@CA_DATA@", &b64("unused")),
            ("@SERVER@", "https://192.0.2.20:6443"),
            ("@OTHER_SERVER@", "https://192.0.2.21:6443"),
        ],
    )
    .replace(
        "    token: @TOKEN@",
        "    auth-provider:\n      name: oidc\n      config:\n        id-token: x",
    );
    let why = kubeconfig::parse(&provider, dir.path(), None).unwrap_err();
    assert!(
        why.contains("auth-provider") && why.contains("deprecated"),
        "{why}"
    );
}

/// An authority of clients: it signs client certificates for the tests
/// of a kubeconfig's client certificate (piece 6.4-I).
struct ClientAuthority {
    key: rcgen::KeyPair,
    cert: rcgen::Certificate,
}

impl ClientAuthority {
    fn new() -> ClientAuthority {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let cert = params.self_signed(&key).unwrap();
        ClientAuthority { key, cert }
    }

    /// A client certificate for `user`, ending `days` from now: its PEM,
    /// its key's PEM and its DER.
    fn issue(&self, user: &str, days: i64) -> (String, String, Vec<u8>) {
        use rcgen::{
            CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair,
        };
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        let mut name = DistinguishedName::new();
        name.push(DnType::CommonName, user);
        params.distinguished_name = name;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::days(1);
        params.not_after = now + time::Duration::days(days);
        let cert = params.signed_by(&key, &self.cert, &self.key).unwrap();
        (cert.pem(), key.serialize_pem(), cert.der().to_vec())
    }

    /// A server for 127.0.0.1 that asks for a client certificate of this
    /// authority, and takes a connection without one (a token's): the
    /// server's authority PEM and its configuration.
    fn server(&self) -> (String, Arc<rustls::ServerConfig>) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, SanType};
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params
            .subject_alt_names
            .push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
        let cert = params.signed_by(&key, &ca, &ca_key).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.cert.der().clone()).unwrap();
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        )
        .allow_unauthenticated()
        .build()
        .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap();
        (ca.pem(), Arc::new(config))
    }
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
        Arc::new(move || Duration::from_millis(read.load(std::sync::atomic::Ordering::SeqCst))),
    );
    fence.confirmed(fence.now());
    (fence, at)
}

/// [6.4-D with 6.4-I] A client of a kubeconfig is gated as the others are:
/// with the gate shut a create and a delete send nothing, whether its
/// credential is a token of the file or a plug-in's. The plug-in's own run
/// is no change of the cluster and is not gated, and a read goes through.
#[tokio::test]
async fn a_change_through_a_kubeconfig_is_refused_while_the_gate_is_shut() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, |asked, _| {
        if asked.method == "DELETE" {
            Reply::Json(
                200,
                serde_json::json!({"kind": "Status", "status": "Success"}).to_string(),
            )
        } else {
            Reply::Json(200, fixture_text("pod-running.json"))
        }
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let command = token_plugin(dir.path(), "client.authentication.k8s.io/v1beta1", None);
    let text = exec_kubeconfig(&ca, api.addr.port(), &command);
    let (fence, at) = fence_now();
    let client = ApiClient::new(kubeconfig_of(dir.path(), &text, None)).with_fence(Some(fence));
    client
        .create_pod(&serde_json::json!({"kind": "Pod"}), false)
        .await
        .unwrap();
    assert_eq!(api.asked().len(), 1);
    assert_eq!(runs(dir.path()), 1);
    // 20 s after the last confirmation: nothing that changes leaves.
    at.fetch_add(20_000, std::sync::atomic::Ordering::SeqCst);
    let refused = client
        .create_pod(&serde_json::json!({"kind": "Pod"}), false)
        .await;
    assert!(
        matches!(&refused, Err(ApiError::Transport(m)) if m.contains("not sent") && m.contains("hub.lock")),
        "{refused:?}"
    );
    assert!(client.delete_pod(POD, Some("uid-1")).await.is_err());
    assert_eq!(api.asked().len(), 1, "nothing was sent");
    // A read and a dry run are not gated.
    client.get_pod(POD).await.unwrap();
    client
        .create_pod(&serde_json::json!({"kind": "Pod"}), true)
        .await
        .unwrap();
    let methods: Vec<String> = api.asked().iter().map(|a| a.method.clone()).collect();
    assert_eq!(methods, ["POST", "GET", "POST"]);
}

/// The time of a connection to the API is the connection's alone: a
/// plug-in that runs longer than it gives its credential, and the request
/// is sent.
#[tokio::test]
async fn a_plugin_s_run_takes_nothing_from_the_connection_s_time() {
    let (ca, server) = tls_pair();
    let api = Api::tls(server, running).await;
    let dir = tempfile::tempdir().unwrap();
    let slow = plugin(
        dir.path(),
        "plugin.sh",
        "sleep 2\ncat <<EOF\n{\"apiVersion\":\"client.authentication.k8s.io/v1beta1\",\
         \"kind\":\"ExecCredential\",\"status\":{\"token\":\"exec-token\"}}\nEOF",
    );
    let text = exec_kubeconfig(&ca, api.addr.port(), &slow);
    let client = ApiClient::new(ApiConfig {
        connect_timeout: Duration::from_secs(1),
        ..kubeconfig_of(dir.path(), &text, None)
    });
    let began = Instant::now();
    client.get_pod(POD).await.unwrap().unwrap();
    assert!(began.elapsed() >= Duration::from_secs(2));
    assert_eq!(bearer(&api.asked()[0]), Some("exec-token"));
}
