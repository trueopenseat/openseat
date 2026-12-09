#![cfg(feature = "connect")]
//! Tokens of Posit Connect's form, the Connect extension's registering
//! requests and the Hub's list of inner routes (stage 3b, piece A of
//! 3b.1; gate G-3's token lines).
//!
//! The Hub is the real one behind its real listener, built inside the test
//! process so that a test can move the clock that sign-in goes by and read
//! the event log and the metrics. The tests speak HTTP to it as Connect's
//! clients, the CLI and a browser do.

mod common;

use axum::body::Body;
use axum::http::{Extensions, Request};
use common::{Jar, Reply, http};
use http_body_util::BodyExt;
use openseat_auth::Clock;
use openseat_ext_connect::InnerApi;
use openseat_hub::api::Ctx;
use openseat_hub::ext::{CONNECT, InnerClient};
use openseat_hub::state::App;
use openseat_hub::{api, listener, startup};
use openseat_store::model::ServerRole;
use openseat_store::repo::{EventRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PASSWORD: &str = "a password of the test";
const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;

/// The clock of the host, moved forward by what a test adds.
#[derive(Default)]
struct MovedClock(AtomicI64);

impl Clock for MovedClock {
    fn now(&self) -> i64 {
        real_now() + self.0.load(Ordering::Relaxed)
    }
}

fn real_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

struct World {
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    clock: Arc<MovedClock>,
    exporter: opentelemetry_sdk::metrics::InMemoryMetricExporter,
    meters: opentelemetry_sdk::metrics::SdkMeterProvider,
    _stop: tokio::sync::watch::Sender<bool>,
    /// A token from a sign-in of `pat`, a publisher, just now.
    pat: String,
    /// A token of the administrator.
    admin: String,
}

/// A password exchanged for a token, replacing the one-time password.
async fn token_for(app: &App, user: &str, otp: &str, admin: bool) -> String {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: user.to_owned(),
        password: otp.to_owned(),
        label: "test".to_owned(),
        admin,
        provider: None,
    };
    let refused = app
        .auth
        .exchange_password(&request, client)
        .await
        .unwrap_err();
    let change: PasswordChangeRequired = serde_json::from_value(refused.detail.unwrap()).unwrap();
    app.auth
        .change_password_with_token(&change.change_token, PASSWORD, Some(client))
        .await
        .unwrap();
    request.password = PASSWORD.to_owned();
    app.auth
        .exchange_password(&request, client)
        .await
        .unwrap()
        .token
}

impl World {
    fn start(enabled: bool) -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        // Held from here on, and handed to the server.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let config = HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n\
             [extensions.connect]\nenabled = {enabled}\n",
            dir.path().display()
        ))
        .unwrap();
        let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
        let meters = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
            .with_reader(
                opentelemetry_sdk::metrics::PeriodicReader::builder(exporter.clone()).build(),
            )
            .build();
        let metrics = openseat_telemetry::Metrics::new(
            &opentelemetry::metrics::MeterProvider::meter(&meters, "test"),
            Arc::new(openseat_telemetry::DropCounts::default()),
        );
        listener::install_crypto_provider();
        let clock = Arc::new(MovedClock::default());
        let (app, pat, admin) = runtime.block_on(async {
            let app = startup::build_with_clock(config, Some(metrics), clock.clone())
                .await
                .unwrap();
            let otp = app.auth.init_admin("admin", None).await.unwrap().password;
            let admin_token = token_for(&app, "admin", &otp, true).await;
            let admin = app
                .auth
                .authenticate_bearer(&admin_token, None)
                .await
                .unwrap();
            let made = app
                .auth
                .create_user(&admin, "pat", None, ServerRole::Publisher)
                .await
                .unwrap();
            let pat = token_for(&app, "pat", &made.password, false).await;
            (app, pat, admin_token)
        });
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = startup::server(&app);
        runtime.spawn(async move {
            let tcp = tokio::net::TcpListener::from_std(held).unwrap();
            listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
        });
        World {
            runtime,
            _dir: dir,
            port,
            app,
            clock,
            exporter,
            meters,
            _stop: stop,
            pat,
            admin,
        }
    }

    fn host(&self) -> String {
        format!("localhost:{}", self.port)
    }

    fn origin(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let mut all = headers.to_vec();
        if !body.is_empty() {
            all.push(("Content-Type", "application/json"));
        }
        let body = (!body.is_empty()).then_some(body.as_bytes());
        http(self.port, method, &self.host(), path, &all, body)
    }

    fn api(&self, method: &str, path: &str, token: &str, json: &str) -> Reply {
        let bearer = format!("Bearer {token}");
        self.request(method, path, &[("Authorization", &bearer)], json)
    }

    /// A request of Connect's clients, with `Authorization: Key`.
    fn connect(&self, method: &str, path: &str, key: Option<&str>) -> Reply {
        let header = key.map(|k| format!("Key {k}"));
        let mut headers = Vec::new();
        if let Some(header) = &header {
            headers.push(("Authorization", header.as_str()));
        }
        self.request(method, path, &headers, "")
    }

    fn advance(&self, by: i64) {
        self.clock.0.fetch_add(by, Ordering::Relaxed);
    }

    /// The `openseat.connect.requests` counts by route and status class.
    fn counts(&self) -> BTreeMap<(String, String), u64> {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
        self.meters.force_flush().unwrap();
        let mut seen = BTreeMap::new();
        for resource in self.exporter.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    if metric.name() != "openseat.connect.requests" {
                        continue;
                    }
                    let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                        panic!("not a counter");
                    };
                    for point in sum.data_points() {
                        let attr = |key: &str| {
                            point
                                .attributes()
                                .find(|kv| kv.key.as_str() == key)
                                .map(|kv| kv.value.to_string())
                                .unwrap_or_default()
                        };
                        seen.insert((attr("route"), attr("status")), point.value());
                    }
                }
            }
        }
        seen
    }

    /// The events of `kind`, newest first, once the writer has written
    /// what it holds.
    fn events(&self, kind: &str) -> Vec<openseat_types::event::Event> {
        self.runtime.block_on(async {
            self.app.events.flush().await;
            let all = self.app.store.list_events(None, None, 500).await.unwrap();
            all.into_iter().filter(|e| e.kind == kind).collect()
        })
    }
}

#[track_caller]
fn refused(reply: &Reply, status: u16, code: &str) {
    assert_eq!(reply.status, status, "{}", reply.text());
    assert_eq!(reply.json()["code"], code, "{}", reply.text());
}

fn is_connect_shape(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[test]
fn a_connect_token_is_made_and_taken_only_as_the_design_says() {
    let w = World::start(true);
    // Made by a recent sign-in: 32 letters and digits, `deploy`, 90 days.
    let made = w.api(
        "POST",
        "/api/v1/tokens",
        &w.pat,
        r#"{"label":"rstudio","form":"connect"}"#,
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let token = made.json();
    let key = token["value"].as_str().unwrap().to_owned();
    assert!(is_connect_shape(&key), "{key}");
    assert_eq!(token["form"], "connect");
    assert_eq!(token["scopes"], serde_json::json!(["deploy"]));
    let expires: openseat_types::api::Timestamp =
        serde_json::from_value(token["expires_at"].clone()).unwrap();
    let days = (expires.as_millis() - w.clock.now()) / DAY;
    assert!((89..=90).contains(&days), "{days}");
    // Never in a log, an event or an error.
    let events = serde_json::to_string(&w.events("token.created")).unwrap();
    assert!(!events.contains(&key));
    assert!(events.contains("\"form\":\"connect\""), "{events}");

    // The form's scopes only; an expiry within the maximum.
    for body in [
        r#"{"label":"x","form":"connect","scopes":["run"]}"#,
        r#"{"label":"x","form":"connect","scopes":["admin"]}"#,
        r#"{"label":"x","form":"connect","scopes":["deploy:demo"]}"#,
        r#"{"label":"x","form":"connect","expires_at":"2099-01-01T00:00:00Z"}"#,
        r#"{"label":"x","scopes":["read"],"expires_at":"2099-01-01T00:00:00Z"}"#,
    ] {
        refused(
            &w.api("POST", "/api/v1/tokens", &w.pat, body),
            400,
            "request.invalid",
        );
    }
    let one_space = w.api(
        "POST",
        "/api/v1/tokens",
        &w.pat,
        r#"{"label":"ci","form":"connect","scopes":["read","deploy:demo"]}"#,
    );
    assert_eq!(one_space.status, 201, "{}", one_space.text());
    assert_eq!(
        one_space.json()["scopes"],
        serde_json::json!(["read", "deploy:demo"])
    );
    // Not by a Connect-form token: it is refused everywhere outside the
    // extension, without a lookup.
    let by_key = w.api(
        "POST",
        "/api/v1/tokens",
        &key,
        r#"{"label":"x","form":"connect"}"#,
    );
    refused(&by_key, 401, "auth.invalid_credentials");
    assert!(by_key.text().contains("Posit Connect"), "{}", by_key.text());
    assert!(!by_key.text().contains(&key));
    refused(
        &w.api("GET", "/api/v1/users/me", &key, ""),
        401,
        "auth.invalid_credentials",
    );
    // A Hub page takes no token at all.
    let page = w.api("GET", "/auth/account", &key, "");
    assert_eq!(page.status, 303, "{}", page.text());
    // Under the extension it works.
    let user = w.connect("GET", "/__api__/v1/user", Some(&key));
    assert_eq!(user.status, 200, "{}", user.text());
    assert_eq!(user.json()["username"], "pat");
    // Listed with its form, never its value.
    let listed = w.api("GET", "/api/v1/tokens", &w.pat, "");
    assert_eq!(listed.status, 200, "{}", listed.text());
    let forms: Vec<_> = listed.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["form"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        forms.iter().filter(|f| *f == "connect").count(),
        2,
        "{forms:?}"
    );
    assert!(!listed.text().contains(&key));
    // Revoked, it stops working at once on this node.
    let id = token["id"].as_str().unwrap();
    assert_eq!(
        w.api("DELETE", &format!("/api/v1/tokens/{id}"), &w.pat, "")
            .status,
        204
    );
    let gone = w.connect("GET", "/__api__/v1/user", Some(&key));
    assert_eq!(gone.status, 401, "{}", gone.text());
    assert_eq!(gone.json()["code"], 30);
    // A sign-in more than 15 minutes old makes none.
    w.advance(16 * MINUTE);
    refused(
        &w.api(
            "POST",
            "/api/v1/tokens",
            &w.pat,
            r#"{"label":"x","form":"connect"}"#,
        ),
        403,
        "auth.recent_signin_required",
    );
}

#[test]
fn without_the_extension_there_is_nothing_under_its_path_and_no_token_of_its_form() {
    let w = World::start(false);
    refused(
        &w.api(
            "POST",
            "/api/v1/tokens",
            &w.pat,
            r#"{"label":"x","form":"connect"}"#,
        ),
        409,
        "connect.disabled",
    );
    for path in ["/__api__/server_settings", "/__api__/v1/user"] {
        assert_eq!(w.connect("GET", path, None).status, 404, "{path}");
    }
    // The account page has no section for them.
    let mut jar = sign_in(&w, "/auth/account");
    let page = browse(&w, &mut jar, "GET", "/auth/account", None);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(!page.text().contains("Posit Connect"));
}

#[test]
fn registering_answers_as_connect_s_clients_expect() {
    let w = World::start(true);
    let key = w
        .api(
            "POST",
            "/api/v1/tokens",
            &w.pat,
            r#"{"label":"rstudio","form":"connect"}"#,
        )
        .json()["value"]
        .as_str()
        .unwrap()
        .to_owned();
    // `server_settings`: the same with a key, without one, with a wrong
    // one, and with RStudio's `anonymous-access`.
    let plain = w.connect("GET", "/__api__/server_settings", None);
    assert_eq!(plain.status, 200, "{}", plain.text());
    assert_eq!(plain.json()["version"], "2025.05.0");
    for headers in [
        vec![("Authorization", format!("Key {key}"))],
        vec![("Authorization", "Key nonsense".to_owned())],
        vec![("X-Auth-Token", "anonymous-access".to_owned())],
    ] {
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let again = w.request("GET", "/__api__/server_settings", &headers, "");
        assert_eq!(again.status, 200);
        assert_eq!(again.json(), plain.json());
    }
    // `v1/user`: `401` in Connect's form without a key, or with a wrong
    // one; the same body for both.
    let none = w.connect("GET", "/__api__/v1/user", None);
    let wrong = w.connect(
        "GET",
        "/__api__/v1/user",
        Some("aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09"),
    );
    assert_eq!((none.status, wrong.status), (401, 401));
    assert_eq!(none.json(), wrong.json());
    assert_eq!(none.json()["code"], 30);
    let user = w.connect("GET", "/__api__/v1/user", Some(&key)).json();
    assert_eq!(user["username"], "pat");
    assert_eq!(user["user_role"], "publisher");
    assert!(user.get("id").is_none(), "{user}");
    // `users/current` and `me`: a stable integer id, the user's number.
    let current = w
        .connect("GET", "/__api__/users/current", Some(&key))
        .json();
    let me = w.connect("GET", "/__api__/me", Some(&key)).json();
    assert!(current["id"].is_i64(), "{current}");
    assert_eq!(current["id"], me["id"]);
    assert_eq!(current["guid"], user["guid"]);
    let number = w.api("GET", "/api/v1/users/me", &w.pat, "").json()["number"].clone();
    assert_eq!(current["id"], number);
    // A session cookie is never read; nor is a token of RStudio's own
    // sign-in.
    let jar = sign_in(&w, "/");
    let cookie = jar.header();
    let by_cookie = w.request("GET", "/__api__/v1/user", &[("Cookie", &cookie)], "");
    assert_eq!(by_cookie.status, 401, "{}", by_cookie.text());
    let ide = w.request(
        "GET",
        "/__api__/v1/user",
        &[("X-Auth-Token", "T0123"), ("X-Auth-Signature", "abc")],
        "",
    );
    assert_eq!(ide.status, 401);
    assert!(
        ide.json()["error"]
            .as_str()
            .unwrap()
            .contains("IDE's sign-in")
    );
    // RStudio's sign-in dialog: `501` with the steps, naming this host.
    let dialog = w.connect("POST", "/__api__/tokens", None);
    assert_eq!(dialog.status, 501);
    let text = dialog.json()["error"].as_str().unwrap().to_owned();
    assert!(
        text.contains(&format!("https://{}/auth/account", w.host())),
        "{text}"
    );
    // What is not served is `501`, counted under its label or `other`.
    let permissions = w.connect("GET", "/__api__/v1/content/abc/permissions", Some(&key));
    assert_eq!(permissions.status, 501);
    assert!(
        permissions.json()["error"]
            .as_str()
            .unwrap()
            .contains("permissions")
    );
    assert_eq!(
        w.connect("GET", "/__api__/v9/whatever", Some(&key)).status,
        501
    );
    assert_eq!(
        w.connect("GET", "/.well-known/openid-configuration", None)
            .status,
        404
    );
    let counts = w.counts();
    let count = |route: &str, status: &str| {
        counts
            .get(&(route.to_owned(), status.to_owned()))
            .copied()
            .unwrap_or(0)
    };
    assert_eq!(count("v1_content_permissions", "5xx"), 1, "{counts:?}");
    assert_eq!(count("other", "5xx"), 1, "{counts:?}");
    assert_eq!(count("tokens", "5xx"), 1, "{counts:?}");
    assert_eq!(count("server_settings", "2xx"), 4, "{counts:?}");
    assert_eq!(count("v1_user", "4xx"), 4, "{counts:?}");
    // Each inner request has an audit record naming the extension, the
    // operation it became and the token, never the token's value.
    let records = w.events("extension.request");
    assert!(!records.is_empty());
    // A wrong key's `401` is counted above, and not recorded.
    assert!(
        records
            .iter()
            .all(|e| e.detail["status"] != 401 && e.actor_id.is_some()),
        "{records:?}"
    );
    let text = serde_json::to_string(&records).unwrap();
    assert!(!text.contains(&key));
    let one = records.iter().find(|e| e.detail["status"] == 200).unwrap();
    assert_eq!(one.detail["extension"], "connect");
    assert_eq!(one.detail["operation"], "GET /api/v1/users/me");
    assert!(one.detail["token"].is_string(), "{:?}", one.detail);
    assert!(one.actor_id.is_some());
}

/// Sends a request on the Hub's own API through the extension's client,
/// from `client`.
async fn inner(
    api: &InnerClient,
    client: IpAddr,
    method: &str,
    path: &str,
    token: &str,
) -> (u16, serde_json::Value) {
    let mut outer = Extensions::new();
    outer.insert(Ctx {
        request_id: "outer-request".to_owned(),
        client,
        https: true,
    });
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = api.call(&outer, request).await;
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[test]
fn a_marked_request_reaches_only_the_inner_routes_whatever_its_token() {
    let w = World::start(true);
    let router = api::router(Arc::clone(&w.app));
    let client = InnerClient::new(router.clone(), CONNECT);
    let publisher: IpAddr = [203, 0, 113, 9].into();
    let refused_paths = [
        ("GET", "/api/v1/tokens"),
        ("POST", "/api/v1/tokens"),
        ("POST", "/api/v1/spaces/demo/runs"),
        ("PUT", "/api/v1/spaces/demo/access"),
        ("DELETE", "/api/v1/spaces/demo"),
    ];
    w.runtime.block_on(async {
        for (method, path) in refused_paths {
            let (status, body) = inner(&client, publisher, method, path, &w.pat).await;
            assert_eq!(status, 403, "{method} {path}: {body}");
            assert_eq!(body["code"], "auth.forbidden", "{method} {path}");
        }
        let (status, _) = inner(&client, publisher, "GET", "/api/v1/users/me", &w.pat).await;
        assert_eq!(status, 200);
        // A token that names nobody: on an inner route, `401` and no
        // record; on another, the gate's `403`, recorded.
        let (status, _) = inner(&client, publisher, "GET", "/api/v1/users/me", "ost_wrong").await;
        assert_eq!(status, 401);
        let (status, _) = inner(&client, publisher, "GET", "/api/v1/tokens", "ost_wrong").await;
        assert_eq!(status, 403);
    });
    // The same token without the mark is served.
    for (method, path) in refused_paths {
        let body = if method == "POST" && path.ends_with("tokens") {
            r#"{"label":"x","scopes":["read"]}"#
        } else {
            ""
        };
        let reply = w.api(method, path, &w.pat, body);
        assert_ne!(reply.status, 403, "{method} {path}: {}", reply.text());
        assert!(reply.status < 500, "{method} {path}: {}", reply.text());
    }
    // The audit record of an inner request has the publisher's address,
    // not the Hub's.
    let records = w.events("extension.request");
    assert_eq!(records.len(), refused_paths.len() + 2);
    assert!(records.iter().all(|e| e.detail["status"] != 401));
    assert!(records.iter().all(|e| e.source_addr == Some(publisher)));
    assert!(
        records
            .iter()
            .all(|e| e.detail["request_id"] == "outer-request")
    );
    let refusals = records.iter().filter(|e| e.detail["status"] == 403).count();
    assert_eq!(refusals, refused_paths.len() + 1);
    let anonymous = records.iter().find(|e| e.actor_id.is_none()).unwrap();
    assert_eq!(anonymous.detail["status"], 403);
}

/// A browser's request: the cookies of `jar`, and for a form the Hub's own
/// `Origin`.
fn browse(w: &World, jar: &mut Jar, method: &str, path: &str, form: Option<&str>) -> Reply {
    let cookies = jar.header();
    let origin = w.origin();
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if !cookies.is_empty() {
        headers.push(("Cookie", &cookies));
    }
    if form.is_some() {
        headers.push(("Origin", &origin));
        headers.push(("Content-Type", "application/x-www-form-urlencoded"));
    }
    let reply = http(
        w.port,
        method,
        &w.host(),
        path,
        &headers,
        form.map(str::as_bytes),
    );
    jar.take(&reply);
    reply
}

/// Signs `pat` in on the sign-in page; the answer leads to `return_to`.
fn sign_in(w: &World, return_to: &str) -> Jar {
    let mut jar = Jar::default();
    sign_in_again(w, &mut jar, return_to);
    jar
}

fn sign_in_again(w: &World, jar: &mut Jar, return_to: &str) {
    let form = format!(
        "username=pat&password={}&return={}",
        PASSWORD.replace(' ', "+"),
        openseat_types::api::encode_segment(return_to)
    );
    let reply = browse(w, jar, "POST", "/auth/signin", Some(&form));
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert_eq!(reply.header("location"), Some(return_to));
}

#[test]
fn the_account_page_makes_a_token_after_a_recent_sign_in_and_revokes_it() {
    let w = World::start(true);
    let mut jar = sign_in(&w, "/auth/account");
    let page = browse(&w, &mut jar, "GET", "/auth/account", None);
    assert!(
        page.text().contains("Tokens for Posit Connect"),
        "{}",
        page.text()
    );
    // Signed in 10 minutes ago: the form asks for the password, and then
    // makes the token, shown once.
    w.advance(10 * MINUTE);
    let form = browse(
        &w,
        &mut jar,
        "GET",
        "/auth/account/connect-tokens/new",
        None,
    );
    assert_eq!(form.status, 200, "{}", form.text());
    let made = browse(
        &w,
        &mut jar,
        "POST",
        "/auth/account/connect-tokens",
        Some(&format!(
            "label=laptop&expires=30&space=&password={}",
            PASSWORD.replace(' ', "+")
        )),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    // The page with the token in it is never kept by a cache.
    assert_eq!(made.header("cache-control"), Some("no-store"));
    let text = made.text();
    let value = text
        .split("<code class=\"value\">")
        .nth(1)
        .and_then(|rest| rest.split('<').next())
        .unwrap()
        .to_owned();
    assert!(is_connect_shape(&value), "{value}");
    assert!(text.contains("connectApiUser"), "{text}");
    assert_eq!(
        w.connect("GET", "/__api__/v1/user", Some(&value)).status,
        200
    );
    // A form post without the page's own `Origin` is refused.
    let cookies = jar.header();
    let forged = http(
        w.port,
        "POST",
        &w.host(),
        "/auth/account/connect-tokens",
        &[
            ("Cookie", &cookies),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(b"label=forged&expires=30&space="),
    );
    assert_eq!(forged.status, 403, "{}", forged.text());
    // No password typed: no token, and the form comes back with its reason.
    w.advance(10 * MINUTE);
    let without = browse(
        &w,
        &mut jar,
        "POST",
        "/auth/account/connect-tokens",
        Some("label=late&expires=90&space=demo"),
    );
    assert_eq!(without.status, 401, "{}", without.text());
    assert!(
        without.text().contains("name=\"password\""),
        "{}",
        without.text()
    );
    // A wrong password makes none either.
    let wrong = browse(
        &w,
        &mut jar,
        "POST",
        "/auth/account/connect-tokens",
        Some("label=late&expires=90&space=demo&password=not+it"),
    );
    assert_eq!(wrong.status, 401, "{}", wrong.text());
    // Neither made a token with that label.
    let listed = w.api("GET", "/api/v1/tokens", &w.pat, "").text();
    assert!(!listed.contains("\"late\""), "{listed}");
    let made = browse(
        &w,
        &mut jar,
        "POST",
        "/auth/account/connect-tokens",
        Some(&format!(
            "label=late&expires=90&space=demo&password={}",
            PASSWORD.replace(' ', "+")
        )),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    // A session still does not pass the API's check of a recent sign-in.
    let session = w.request(
        "POST",
        "/api/v1/tokens",
        &[("Cookie", &jar.header()), ("Origin", &w.origin())],
        r#"{"label":"x","form":"connect"}"#,
    );
    assert_eq!(session.status, 401, "{}", session.text());
    // Both are listed, with a revoke button each; one is revoked.
    let page = browse(&w, &mut jar, "GET", "/auth/account", None).text();
    assert!(page.contains("laptop") && page.contains("late"), "{page}");
    assert!(page.contains("read deploy:demo"), "{page}");
    let tokens = w.api("GET", "/api/v1/tokens", &w.pat, "").json();
    let laptop = tokens["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["label"] == "laptop")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let revoked = browse(
        &w,
        &mut jar,
        "POST",
        &format!("/auth/account/connect-tokens/{laptop}/revoke"),
        Some(""),
    );
    assert_eq!(revoked.status, 303, "{}", revoked.text());
    assert_eq!(
        w.connect("GET", "/__api__/v1/user", Some(&value)).status,
        401
    );
}

/// The registering requests of Connect's clients, as recorded against
/// Posit Connect (rsconnect-python 1.34.1 `rsconnect add`, R's rsconnect
/// 1.12.0 `addServer()` and `connectApiUser()`): method, path, the
/// `Authorization` or `X-Auth-Token` sent, and the status Connect gave.
/// `KEY` stands for a valid key and `wrongkey` was sent as it is.
const RECORDED: [(&str, &str, &str, &str, &str, u16); 8] = [
    (
        "py-add",
        "GET",
        "/__api__/server_settings",
        "Key KEY",
        "",
        200,
    ),
    ("py-add", "GET", "/__api__/v1/user", "Key KEY", "", 200),
    (
        "py-badkey",
        "GET",
        "/__api__/server_settings",
        "Key wrongkey",
        "",
        200,
    ),
    (
        "py-badkey",
        "GET",
        "/__api__/v1/user",
        "Key wrongkey",
        "",
        401,
    ),
    (
        "r-addserver",
        "GET",
        "/__api__/server_settings",
        "",
        "anonymous-access",
        200,
    ),
    (
        "r-connectapiuser",
        "GET",
        "/__api__/users/current",
        "Key KEY",
        "",
        200,
    ),
    (
        "r-badkey",
        "GET",
        "/__api__/users/current",
        "Key wrongkey",
        "",
        401,
    ),
    (
        "min-r-add",
        "GET",
        "/__api__/users/current",
        "Key KEY",
        "",
        200,
    ),
];

#[test]
fn the_recorded_registrations_of_connect_s_clients_get_connect_s_statuses() {
    let w = World::start(true);
    let key = w
        .api(
            "POST",
            "/api/v1/tokens",
            &w.pat,
            r#"{"label":"replay","form":"connect"}"#,
        )
        .json()["value"]
        .as_str()
        .unwrap()
        .to_owned();
    for (journey, method, path, authorization, x_auth_token, status) in RECORDED {
        let authorization = authorization.replace("KEY", &key);
        let mut headers = vec![("User-Agent", "replay")];
        if !authorization.is_empty() {
            headers.push(("Authorization", &authorization));
        }
        if !x_auth_token.is_empty() {
            headers.push(("X-Auth-Token", x_auth_token));
        }
        let reply = w.request(method, path, &headers, "");
        assert_eq!(reply.status, status, "{journey} {path}: {}", reply.text());
        let body = reply.json();
        // What the clients read of each answer.
        match (path, status) {
            ("/__api__/server_settings", _) => assert!(body["version"].is_string()),
            ("/__api__/v1/user", 200) => {
                assert_eq!(body["username"], "pat");
                assert!(body["guid"].is_string());
            }
            ("/__api__/users/current", 200) => {
                assert!(body["id"].is_i64(), "{body}");
                assert_eq!(body["username"], "pat");
            }
            _ => assert!(body["error"].is_string(), "{body}"),
        }
    }
}

/// `rsconnect add` of rsconnect-python, run for real where
/// `OPENSEAT_RSCONNECT` names the program. Skipped where it is not set,
/// unless `OPENSEAT_REQUIRE_CLIENTS=1`.
#[test]
fn rsconnect_add_registers_the_hub_where_rsconnect_python_is_installed() {
    let Some(program) = common::client_program("OPENSEAT_RSCONNECT", "rsconnect-python's program")
        .map(std::path::PathBuf::from)
    else {
        return;
    };
    assert!(program.is_file(), "no rsconnect at {}", program.display());
    let w = World::start(true);
    let key = w
        .api(
            "POST",
            "/api/v1/tokens",
            &w.pat,
            r#"{"label":"rsconnect","form":"connect"}"#,
        )
        .json()["value"]
        .as_str()
        .unwrap()
        .to_owned();
    let home = tempfile::tempdir().unwrap();
    let run = |key: &str| {
        std::process::Command::new(&program)
            .args(["add", "--server"])
            .arg(format!("http://localhost:{}", w.port))
            .args(["--name", "hub", "--api-key", key])
            .env("HOME", home.path())
            .env("NO_PROXY", "localhost,127.0.0.1")
            .env("no_proxy", "localhost,127.0.0.1")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .output()
            .unwrap()
    };
    let added = run(&key);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&added.stdout),
        String::from_utf8_lossy(&added.stderr)
    );
    assert!(added.status.success(), "{said}");
    assert!(!said.contains(&key), "{said}");
    let refused = run("aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09");
    assert!(!refused.status.success());
}

/// A Connect-form key for `pat`, made with `pat`'s recent sign-in.
fn connect_key(w: &World, label: &str) -> String {
    let made = w.api(
        "POST",
        "/api/v1/tokens",
        &w.pat,
        &format!(r#"{{"label":"{label}","form":"connect"}}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    made.json()["value"].as_str().unwrap().to_owned()
}

#[test]
fn publisher_s_preflight_requests_are_answered() {
    let w = World::start(true);
    let key = connect_key(&w, "publisher");
    let json_type = |reply: &Reply| {
        assert!(
            reply
                .header("content-type")
                .is_some_and(|t| t.starts_with("application/json")),
            "{:?}",
            reply.headers
        );
    };
    let applications = w.connect("GET", "/__api__/server_settings/applications", Some(&key));
    assert_eq!(applications.status, 200, "{}", applications.text());
    json_type(&applications);
    // Public spaces are allowed by default.
    assert_eq!(
        applications.json()["access_types"],
        serde_json::json!(["acl", "logged_in", "all"])
    );
    for path in [
        "/__api__/server_settings/scheduler",
        "/__api__/server_settings/scheduler/python-shiny",
    ] {
        let reply = w.connect("GET", path, Some(&key));
        assert_eq!(reply.status, 200, "{path}: {}", reply.text());
        json_type(&reply);
        assert_eq!(reply.json()["max_processes"], 0, "{path}");
    }
    let python = w.connect("GET", "/__api__/v1/server_settings/python", Some(&key));
    assert_eq!(python.status, 200, "{}", python.text());
    json_type(&python);
    assert_eq!(python.json()["installations"][0]["version"], "3.13");
    assert_eq!(python.json()["api_enabled"], true);
    for runtime in ["r", "quarto"] {
        let reply = w.connect(
            "GET",
            &format!("/__api__/v1/server_settings/{runtime}"),
            Some(&key),
        );
        assert_eq!(reply.status, 200, "{runtime}: {}", reply.text());
        assert_eq!(reply.json()["installations"], serde_json::json!([]));
        assert_eq!(reply.json()["status"]["usable"], false, "{runtime}");
    }
    // Publisher takes only a `404` of Connect's form for Node.js.
    let nodejs = w.connect("GET", "/__api__/v1/server_settings/nodejs", Some(&key));
    assert_eq!(nodejs.status, 404, "{}", nodejs.text());
    assert_eq!(nodejs.json()["code"], 4);
    json_type(&nodejs);
    let integrations = w.connect("GET", "/__api__/v1/oauth/integrations", Some(&key));
    assert_eq!(integrations.status, 200, "{}", integrations.text());
    assert_eq!(integrations.json(), serde_json::json!([]));
    // Each needs a key.
    for path in [
        "/__api__/server_settings/applications",
        "/__api__/server_settings/scheduler",
        "/__api__/v1/server_settings/python",
        "/__api__/v1/server_settings/nodejs",
        "/__api__/v1/oauth/integrations",
    ] {
        let reply = w.connect("GET", path, None);
        assert_eq!(reply.status, 401, "{path}");
        assert_eq!(reply.json()["code"], 30, "{path}");
    }
    // The account as the clients read it.
    let user = w.connect("GET", "/__api__/v1/user", Some(&key));
    json_type(&user);
    assert_eq!(user.json()["confirmed"], true);
    assert_eq!(user.json()["locked"], false);
}

#[test]
fn a_hub_token_is_taken_as_a_key_under_the_extension() {
    let w = World::start(true);
    // `rsconnect` and `rsconnect-python` take any key: an `ost_` token
    // works in `Authorization: Key` under `/__api__`.
    assert!(w.pat.starts_with("ost_"));
    let user = w.connect("GET", "/__api__/v1/user", Some(&w.pat));
    assert_eq!(user.status, 200, "{}", user.text());
    assert_eq!(user.json()["username"], "pat");
    let current = w.connect("GET", "/__api__/users/current", Some(&w.pat));
    assert_eq!(current.status, 200, "{}", current.text());
    assert!(current.json()["id"].is_i64());
}

#[test]
fn a_connect_key_is_refused_at_a_space() {
    let w = World::start(true);
    let key = connect_key(&w, "laptop");
    let made = w.api(
        "POST",
        "/api/v1/spaces",
        &w.pat,
        r#"{"name":"demo","type":"fastapi"}"#,
    );
    assert_eq!(made.status, 201, "{}", made.text());
    // A private space, called as Connect's content is: the key is not
    // looked up, so the space is not opened and its application is not
    // reached.
    let host = format!("demo.apps.test:{}", w.port);
    for authorization in [format!("Bearer {key}"), format!("Key {key}")] {
        let reply = http(
            w.port,
            "GET",
            &host,
            "/",
            &[
                ("Authorization", authorization.as_str()),
                ("Accept", "application/json"),
            ],
            None,
        );
        assert_eq!(reply.status, 401, "{authorization}: {}", reply.text());
        assert!(!reply.text().contains(&key));
    }
}

#[test]
fn a_disabled_account_s_key_and_an_expired_key_get_the_same_401() {
    let w = World::start(true);
    let wrong = w.connect(
        "GET",
        "/__api__/v1/user",
        Some("aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09"),
    );
    assert_eq!(wrong.status, 401);
    // A key of an account that is then disabled.
    let dee_key = w.runtime.block_on(async {
        let admin = w
            .app
            .auth
            .authenticate_bearer(&w.admin, None)
            .await
            .unwrap();
        let made = w
            .app
            .auth
            .create_user(&admin, "dee", None, ServerRole::Publisher)
            .await
            .unwrap();
        token_for(&w.app, "dee", &made.password, false).await
    });
    let made = w.api(
        "POST",
        "/api/v1/tokens",
        &dee_key,
        r#"{"label":"dee","form":"connect"}"#,
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let dee_connect = made.json()["value"].as_str().unwrap().to_owned();
    assert_eq!(
        w.connect("GET", "/__api__/v1/user", Some(&dee_connect))
            .status,
        200
    );
    w.runtime.block_on(async {
        let admin = w
            .app
            .auth
            .authenticate_bearer(&w.admin, None)
            .await
            .unwrap();
        let dee = w.app.store.user_by_name("dee").await.unwrap().unwrap();
        w.app
            .auth
            .update_user(
                &admin,
                dee.id,
                dee.revision,
                openseat_auth::admin::UserChange {
                    email: None,
                    role: None,
                    disabled: Some(true),
                },
            )
            .await
            .unwrap();
    });
    let disabled = w.connect("GET", "/__api__/v1/user", Some(&dee_connect));
    assert_eq!(disabled.status, 401, "{}", disabled.text());
    assert_eq!(disabled.json(), wrong.json());

    // A key past its expiry.
    let made = w.api(
        "POST",
        "/api/v1/tokens",
        &w.pat,
        r#"{"label":"short","form":"connect","expires_at":"2000-01-01T00:00:00Z"}"#,
    );
    assert_eq!(made.status, 400, "an expiry in the past is refused");
    let key = connect_key(&w, "ninety");
    assert_eq!(w.connect("GET", "/__api__/v1/user", Some(&key)).status, 200);
    w.advance(91 * DAY);
    let expired = w.connect("GET", "/__api__/v1/user", Some(&key));
    assert_eq!(expired.status, 401, "{}", expired.text());
    assert_eq!(expired.json(), wrong.json());
    // Neither left an audit record of its refusal.
    assert!(
        w.events("extension.request")
            .iter()
            .all(|e| e.detail["status"] != 401)
    );
}

#[test]
fn the_account_page_offers_lifetimes_within_the_maximum_and_shows_last_use() {
    let w = World::start(true);
    let mut jar = sign_in(&w, "/auth/account");
    let form = browse(
        &w,
        &mut jar,
        "GET",
        "/auth/account/connect-tokens/new",
        None,
    )
    .text();
    assert!(form.contains("<option value=\"90\" selected>"), "{form}");
    assert!(form.contains("<option value=\"365\">"), "{form}");
    assert!(form.contains("200 bytes"), "{form}");
    // Only the lifetimes offered are taken.
    let refused = browse(
        &w,
        &mut jar,
        "POST",
        "/auth/account/connect-tokens",
        Some("label=x&expires=400&space="),
    );
    assert_eq!(refused.status, 400, "{}", refused.text());
    // A label of more than 200 bytes, though of fewer characters.
    let long = "%C3%A9".repeat(101);
    let refused = browse(
        &w,
        &mut jar,
        "POST",
        "/auth/account/connect-tokens",
        Some(&format!("label={long}&expires=30&space=")),
    );
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(refused.text().contains("200 bytes"), "{}", refused.text());
    // Unused, then used.
    let key = connect_key(&w, "desk");
    let page = browse(&w, &mut jar, "GET", "/auth/account", None).text();
    assert!(page.contains("<dt>Last used</dt><dd>Never</dd>"), "{page}");
    assert_eq!(w.connect("GET", "/__api__/v1/user", Some(&key)).status, 200);
    let page = browse(&w, &mut jar, "GET", "/auth/account", None).text();
    assert!(page.contains("desk"), "{page}");
    assert!(!page.contains("<dd>Never</dd>"), "{page}");
    // An expired one is not listed.
    w.advance(91 * DAY);
    let mut jar = sign_in(&w, "/auth/account");
    let page = browse(&w, &mut jar, "GET", "/auth/account", None).text();
    assert!(!page.contains("desk"), "{page}");
    assert!(page.contains("You have none"), "{page}");
}
