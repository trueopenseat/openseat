//! The Hub's API and listener inside the test process: no instance is
//! started and nothing is fetched from the network.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_hub::api::{self, Ctx, ErrorMark, Unrouted};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::api::{Method, ROUTES, SseDecoder};
use openseat_types::config::HubConfig;
use openseat_types::id::DeploymentId;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const PASSWORD: &str = "a password of the test";

struct Fixture {
    _dir: tempfile::TempDir,
    app: Arc<App>,
    router: axum::Router,
    /// A token of the administrator with every scope.
    admin: String,
}

fn config(dir: &std::path::Path, extra: &str) -> HubConfig {
    // `extra` is lines of `[server]`, optionally followed by an
    // `[isolation]` table. With that table the configuration names no
    // backend, which means the `systemd` one.
    let (server, isolation) = match extra.split_once("[isolation]") {
        Some((server, rest)) => (server, format!("[isolation]{rest}\n")),
        None => (extra, String::new()),
    };
    let backends = if isolation.is_empty() {
        "[[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n"
    } else {
        ""
    };
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n{1}\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [limits]\nbundle_size = \"64KiB\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n{2}",
        dir.display(),
        server,
        format_args!("{isolation}{backends}"),
    ))
    .unwrap()
}

/// A password exchanged for a token, replacing the one-time password.
async fn token_for(app: &App, user: &str, otp: &str, admin: bool) -> String {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: user.to_owned(),
        password: otp.to_owned(),
        label: "test".to_owned(),
        admin,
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

async fn fixture_with(extra: &str) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let app = startup::build(config(dir.path(), extra), None)
        .await
        .unwrap();
    startup::recover(&app).await.unwrap();
    let otp = app.auth.init_admin("admin", None).await.unwrap().password;
    let admin = token_for(&app, "admin", &otp, true).await;
    Fixture {
        router: api::router(Arc::clone(&app)),
        app,
        admin,
        _dir: dir,
    }
}

async fn fixture() -> Fixture {
    fixture_with("allow_insecure_cookies = true").await
}

struct Answer {
    status: StatusCode,
    unrouted: bool,
    error: Option<String>,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&self.body)))
    }
}

async fn send(
    fixture: &Fixture,
    method: &str,
    path: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> Answer {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(body.into()).unwrap();
    request.extensions_mut().insert(Ctx {
        request_id: "test-request".to_owned(),
        client: [127, 0, 0, 1].into(),
        https: false,
    });
    let response = fixture.router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Answer {
        status: parts.status,
        unrouted: parts.extensions.get::<Unrouted>().is_some(),
        error: parts
            .extensions
            .get::<ErrorMark>()
            .map(|mark| mark.0.code.as_str().to_owned()),
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn json(
    fixture: &Fixture,
    method: &str,
    path: &str,
    token: &str,
    body: serde_json::Value,
) -> Answer {
    send(
        fixture,
        method,
        path,
        Some(token),
        &[("content-type", "application/json")],
        body.to_string(),
    )
    .await
}

/// A route's path with something in each variable segment.
fn concrete(template: &str) -> String {
    template
        .replace("{name}", "nothing-here")
        .replace("{id}", &DeploymentId::new().to_string())
        .replace("{number}", "1")
        .replace("{secret}", "A_NAME")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_of_the_api_is_mounted() {
    let fixture = fixture().await;
    assert_eq!(ROUTES.len(), 43);
    for route in ROUTES {
        let path = concrete(route.path);
        let mut headers = vec![("content-type", "application/json")];
        if route.if_match {
            headers.push(("if-match", "1"));
        }
        let body = if route.method == Method::Get {
            Body::empty()
        } else {
            Body::from("{}")
        };
        let answer = send(
            &fixture,
            route.method.as_str(),
            &path,
            Some(&fixture.admin),
            &headers,
            body,
        )
        .await;
        assert!(
            !answer.unrouted,
            "{} {} is not mounted",
            route.method, route.path
        );
        assert_ne!(
            answer.status,
            StatusCode::METHOD_NOT_ALLOWED,
            "{} {}",
            route.method,
            route.path
        );
        // A `404` here is a handler saying that the made-up space, user or
        // deployment does not exist, in the API's own shape.
        if answer.status == StatusCode::NOT_FOUND {
            assert_eq!(
                answer.error.as_deref(),
                Some("request.not_found"),
                "{} {}",
                route.method,
                route.path
            );
        }
        assert_ne!(
            answer.status,
            StatusCode::UNAUTHORIZED,
            "{} {}",
            route.method,
            route.path
        );
    }
    // What is not a route says so, and a route does not take other methods.
    let nowhere = send(
        &fixture,
        "GET",
        "/api/v1/nowhere",
        Some(&fixture.admin),
        &[],
        Body::empty(),
    )
    .await;
    assert!(nowhere.unrouted);
    assert_eq!(nowhere.status, StatusCode::NOT_FOUND);
    let wrong = send(
        &fixture,
        "DELETE",
        "/api/v1/meta",
        Some(&fixture.admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(wrong.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_but_meta_and_sign_in_answers_without_a_credential() {
    let fixture = fixture().await;
    for route in ROUTES {
        let path = concrete(route.path);
        let headers: &[(&str, &str)] = if route.if_match {
            &[("if-match", "1"), ("content-type", "application/json")]
        } else {
            &[("content-type", "application/json")]
        };
        let body = if route.method == Method::Get {
            ""
        } else {
            "{}"
        };
        let open = [
            openseat_types::api::meta::GET.path,
            // Takes a user name and password in its body instead.
            openseat_types::api::auth::TOKEN.path,
        ]
        .contains(&route.path);
        for token in [None, Some("ost_not-a-token"), Some("")] {
            let answer = send(&fixture, route.method.as_str(), &path, token, headers, body).await;
            if open {
                assert_ne!(answer.status, StatusCode::UNAUTHORIZED, "{}", route.path);
            } else {
                assert_eq!(
                    (answer.status, answer.error.as_deref()),
                    (StatusCode::UNAUTHORIZED, Some("auth.invalid_credentials")),
                    "{} {} with {token:?}",
                    route.method,
                    route.path
                );
            }
        }
    }
    let meta = send(&fixture, "GET", "/api/v1/meta", None, &[], Body::empty())
        .await
        .json();
    assert_eq!(meta["api_versions"][0], "v1");
    assert_eq!(meta["content_domain"], "apps.test");
    assert_eq!(meta["limits"]["bundle_bytes"], 64 * 1024);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn roles_scopes_revisions_and_limits_are_enforced() {
    let fixture = fixture().await;
    let admin = fixture.admin.as_str();

    // --- users: created with a one-time password, listed in pages ---
    for name in ["carol", "dave", "erin"] {
        let role = if name == "erin" {
            "viewer"
        } else {
            "publisher"
        };
        let made = json(
            &fixture,
            "POST",
            "/api/v1/users",
            admin,
            serde_json::json!({"name": name, "role": role}),
        )
        .await;
        assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
        assert!(made.json()["one_time_password"].is_string());
    }
    let first = send(
        &fixture,
        "GET",
        "/api/v1/users?limit=2",
        Some(admin),
        &[],
        Body::empty(),
    )
    .await
    .json();
    assert_eq!(first["items"].as_array().unwrap().len(), 2);
    assert_eq!(first["next"], "carol");
    let rest = send(
        &fixture,
        "GET",
        "/api/v1/users?limit=2&after=carol",
        Some(admin),
        &[],
        Body::empty(),
    )
    .await
    .json();
    let names: Vec<&str> = rest["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["dave", "erin"]);
    assert!(rest["next"].is_null());
    assert!(first.to_string().find("password_hash").is_none());
    // An unknown query key is refused, not ignored.
    let odd = send(
        &fixture,
        "GET",
        "/api/v1/users?page=2",
        Some(admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(
        (odd.status, odd.error.as_deref()),
        (StatusCode::BAD_REQUEST, Some("request.invalid"))
    );

    // --- If-Match: required, and stale revisions are refused ---
    let carol = send(
        &fixture,
        "GET",
        "/api/v1/users/carol",
        Some(admin),
        &[],
        Body::empty(),
    )
    .await
    .json();
    let revision = carol["revision"].as_i64().unwrap();
    let patch = serde_json::json!({"email": "carol@example.com"}).to_string();
    let without = send(
        &fixture,
        "PATCH",
        "/api/v1/users/carol",
        Some(admin),
        &[("content-type", "application/json")],
        patch.clone(),
    )
    .await;
    assert_eq!(
        (without.status, without.error.as_deref()),
        (StatusCode::BAD_REQUEST, Some("request.invalid"))
    );
    let stale = (revision + 7).to_string();
    let refused = send(
        &fixture,
        "PATCH",
        "/api/v1/users/carol",
        Some(admin),
        &[("if-match", &stale)],
        patch.clone(),
    )
    .await;
    assert_eq!(
        (refused.status, refused.error.as_deref()),
        (StatusCode::CONFLICT, Some("conflict.revision"))
    );
    let current = format!("\"{revision}\"");
    let updated = send(
        &fixture,
        "PATCH",
        "/api/v1/users/carol",
        Some(admin),
        &[("if-match", &current)],
        patch,
    )
    .await;
    assert_eq!(updated.status, StatusCode::OK, "{:?}", updated.json());
    assert_eq!(updated.json()["email"], "carol@example.com");
    assert!(updated.json()["revision"].as_i64().unwrap() > revision);

    // --- roles: a publisher creates spaces, a viewer does not, nobody
    // but an administrator manages users ---
    let otp = |name: &str| {
        let fixture = &fixture;
        let name = name.to_owned();
        async move {
            let reset = send(
                fixture,
                "GET",
                &format!("/api/v1/users/{name}"),
                Some(admin),
                &[],
                Body::empty(),
            )
            .await
            .json();
            let revision = reset["revision"].to_string();
            let reset = send(
                fixture,
                "PATCH",
                &format!("/api/v1/users/{name}"),
                Some(admin),
                &[("if-match", &revision)],
                serde_json::json!({"reset_password": true}).to_string(),
            )
            .await
            .json();
            reset["one_time_password"].as_str().unwrap().to_owned()
        }
    };
    let carol_token = token_for(&fixture.app, "carol", &otp("carol").await, false).await;
    let erin_token = token_for(&fixture.app, "erin", &otp("erin").await, false).await;
    let space = |name: &str| serde_json::json!({"name": name, "type": "fastapi"});
    let made = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &carol_token,
        space("carols"),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    assert_eq!(made.json()["owner"], "carol");
    assert_eq!(made.json()["state"], "not_deployed");
    assert_eq!(made.json()["url"], "http://carols.apps.test:8443/");
    let taken = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &carol_token,
        space("carols"),
    )
    .await;
    assert_eq!(
        (taken.status, taken.error.as_deref()),
        (StatusCode::CONFLICT, Some("conflict.name_taken"))
    );
    let viewer = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &erin_token,
        space("erins"),
    )
    .await;
    assert_eq!(
        (viewer.status, viewer.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("auth.forbidden"))
    );
    let reserved = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &carol_token,
        space("admin"),
    )
    .await;
    assert_eq!(reserved.status, StatusCode::BAD_REQUEST);
    let unknown = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &carol_token,
        serde_json::json!({"name": "x1", "type": "cobol"}),
    )
    .await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    assert!(
        unknown.json()["message"]
            .as_str()
            .unwrap()
            .contains("fastapi")
    );
    // A public space is not offered where content is not isolated.
    let public = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &carol_token,
        serde_json::json!({"name": "open", "type": "fastapi", "visibility": "public"}),
    )
    .await;
    assert_eq!(
        public.error.as_deref(),
        Some("isolation.protection_missing")
    );
    for path in ["/api/v1/users", "/api/v1/groups", "/api/v1/admin/status"] {
        let refused = send(
            &fixture,
            "GET",
            path,
            Some(&carol_token),
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(
            (refused.status, refused.error.as_deref()),
            (StatusCode::FORBIDDEN, Some("auth.forbidden")),
            "{path}"
        );
    }
    // The administrator's token without the `admin` scope is no better.
    let plain_admin = json(
        &fixture,
        "POST",
        "/api/v1/tokens",
        admin,
        serde_json::json!({"label": "ci", "scopes": ["read", "deploy"]}),
    )
    .await;
    assert_eq!(plain_admin.status, StatusCode::CREATED);
    let plain_admin = plain_admin.json()["value"].as_str().unwrap().to_owned();
    let refused = send(
        &fixture,
        "GET",
        "/api/v1/users",
        Some(&plain_admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    // --- visibility of spaces: erin sees nothing of a private space ---
    let hidden = send(
        &fixture,
        "GET",
        "/api/v1/spaces/carols",
        Some(&erin_token),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(
        (hidden.status, hidden.error.as_deref()),
        (StatusCode::NOT_FOUND, Some("request.not_found"))
    );
    let listed = send(
        &fixture,
        "GET",
        "/api/v1/spaces",
        Some(&erin_token),
        &[],
        Body::empty(),
    )
    .await
    .json();
    assert_eq!(listed["items"].as_array().unwrap().len(), 0);
    // A rule makes her a viewer: she sees it and may change nothing.
    let access = send(
        &fixture,
        "GET",
        "/api/v1/spaces/carols/access",
        Some(&carol_token),
        &[],
        Body::empty(),
    )
    .await
    .json();
    let revision = access["revision"].to_string();
    let rule = serde_json::json!({"visibility": "private", "rules": [{"principal_kind": "user", "principal": "erin", "role": "collaborator"}]});
    let put = send(
        &fixture,
        "PUT",
        "/api/v1/spaces/carols/access",
        Some(&carol_token),
        &[("if-match", &revision)],
        rule.to_string(),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{:?}", put.json());
    assert_eq!(put.json()["rules"][0]["principal"], "erin");
    let seen = send(
        &fixture,
        "GET",
        "/api/v1/spaces/carols",
        Some(&erin_token),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(seen.status, StatusCode::OK);
    // The server role `viewer` caps what a rule can give.
    let no_deploy = json(
        &fixture,
        "POST",
        "/api/v1/spaces/carols/restart",
        &erin_token,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(
        (no_deploy.status, no_deploy.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("auth.forbidden"))
    );
    let ghost = serde_json::json!({"visibility": "private", "rules": [{"principal_kind": "user", "principal": "nobody", "role": "viewer"}]});
    let revision = put.json()["revision"].to_string();
    let refused = send(
        &fixture,
        "PUT",
        "/api/v1/spaces/carols/access",
        Some(&carol_token),
        &[("if-match", &revision)],
        ghost.to_string(),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);

    // --- scopes: a token for one space is of no use on another ---
    json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &carol_token,
        space("other"),
    )
    .await;
    let scoped = json(
        &fixture,
        "POST",
        "/api/v1/tokens",
        &carol_token,
        serde_json::json!({"label": "one space", "scopes": ["deploy:carols"]}),
    )
    .await;
    assert_eq!(scoped.status, StatusCode::CREATED, "{:?}", scoped.json());
    let scoped = scoped.json()["value"].as_str().unwrap().to_owned();
    let own = send(
        &fixture,
        "GET",
        "/api/v1/spaces/carols",
        Some(&scoped),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(own.status, StatusCode::OK);
    let other = send(
        &fixture,
        "GET",
        "/api/v1/spaces/other",
        Some(&scoped),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(
        (other.status, other.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("auth.forbidden"))
    );
    let read_only = json(
        &fixture,
        "POST",
        "/api/v1/tokens",
        &carol_token,
        serde_json::json!({"label": "reader", "scopes": ["read"]}),
    )
    .await;
    let read_only = read_only.json()["value"].as_str().unwrap().to_owned();
    let refused = json(
        &fixture,
        "POST",
        "/api/v1/spaces/carols/restart",
        &read_only,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(
        (refused.status, refused.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("auth.forbidden"))
    );
    // A token cannot mint a scope it lacks.
    let more = json(
        &fixture,
        "POST",
        "/api/v1/tokens",
        &read_only,
        serde_json::json!({"label": "more", "scopes": ["deploy"]}),
    )
    .await;
    assert_eq!(more.status, StatusCode::FORBIDDEN);
    // Token values are listed never; revoking works at once.
    let tokens = send(
        &fixture,
        "GET",
        "/api/v1/tokens",
        Some(&carol_token),
        &[],
        Body::empty(),
    )
    .await
    .json();
    assert!(tokens["items"].as_array().unwrap().len() >= 3);
    assert!(!tokens.to_string().contains("ost_"), "{tokens}");
    let reader_id = tokens["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["label"] == "reader")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let revoked = send(
        &fixture,
        "DELETE",
        &format!("/api/v1/tokens/{reader_id}"),
        Some(&carol_token),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    let gone = send(
        &fixture,
        "GET",
        "/api/v1/users/me",
        Some(&read_only),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(gone.status, StatusCode::UNAUTHORIZED);

    // --- bundles: the size limit holds with and without a declared length ---
    let big = vec![0u8; 80 * 1024];
    let declared = send(
        &fixture,
        "POST",
        "/api/v1/spaces/carols/bundles",
        Some(&carol_token),
        &[("content-length", "81920")],
        big.clone(),
    )
    .await;
    assert_eq!(
        (declared.status, declared.error.as_deref()),
        (StatusCode::BAD_REQUEST, Some("deploy.bundle_rejected"))
    );
    assert_eq!(declared.json()["detail"], "too_large");
    let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
        big.chunks(4096).map(|c| Ok(c.to_vec())).collect();
    let streamed = send(
        &fixture,
        "POST",
        "/api/v1/spaces/carols/bundles",
        Some(&carol_token),
        &[],
        Body::from_stream(tokio_stream::iter(chunks)),
    )
    .await;
    assert_eq!(
        (streamed.status, streamed.error.as_deref()),
        (StatusCode::BAD_REQUEST, Some("deploy.bundle_rejected"))
    );
    // What is not an archive is the bundle's fault, not the Hub's.
    let garbage = send(
        &fixture,
        "POST",
        "/api/v1/spaces/carols/bundles",
        Some(&carol_token),
        &[],
        "this is not a tar.gz",
    )
    .await;
    assert_eq!(
        (garbage.status, garbage.error.as_deref()),
        (StatusCode::BAD_REQUEST, Some("deploy.bundle_rejected"))
    );
    assert_eq!(garbage.json()["fault"], "bundle");
    // A deployment cannot name a bundle the space does not have.
    let no_bundle = json(
        &fixture,
        "POST",
        "/api/v1/spaces/carols/deployments",
        &carol_token,
        serde_json::json!({"bundle_id": DeploymentId::new().to_string()}),
    )
    .await;
    assert_eq!(no_bundle.status, StatusCode::NOT_FOUND);

    // --- detect: evaluated off the request threads, best match first ---
    let detect = serde_json::json!({
        "files": [{"path": "main.py", "size": 10}, {"path": "uv.lock", "size": 60}],
        "contents": {"uv.lock": "version = 1\n[[package]]\nname = \"fastapi\"\n[[package]]\nname = \"uvicorn\"\n"}
    });
    let matches = json(
        &fixture,
        "POST",
        "/api/v1/content-types/detect",
        &erin_token,
        detect,
    )
    .await
    .json();
    assert_eq!(matches["matches"][0]["type"], "fastapi");
    let types = send(
        &fixture,
        "GET",
        "/api/v1/content-types",
        Some(&erin_token),
        &[],
        Body::empty(),
    )
    .await
    .json();
    let names: Vec<&str> = types["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["fastapi", "shiny-python", "streamlit"]);

    // --- settings of a space that is not deployed apply at once ---
    let carols = send(
        &fixture,
        "GET",
        "/api/v1/spaces/carols",
        Some(&carol_token),
        &[],
        Body::empty(),
    )
    .await
    .json();
    let revision = carols["revision"].to_string();
    let patch =
        serde_json::json!({"title": "Carol's", "settings": {"capacity": {"max_instances": 2}}});
    let patched = send(
        &fixture,
        "PATCH",
        "/api/v1/spaces/carols",
        Some(&carol_token),
        &[("if-match", &revision)],
        patch.to_string(),
    )
    .await;
    assert_eq!(patched.status, StatusCode::OK, "{:?}", patched.json());
    assert_eq!(patched.json()["title"], "Carol's");
    assert_eq!(patched.json()["settings"]["capacity"]["max_instances"], 2);
    let too_many = serde_json::json!({"settings": {"capacity": {"max_instances": 100000}}});
    let revision = patched.json()["revision"].to_string();
    let refused = send(
        &fixture,
        "PATCH",
        "/api/v1/spaces/carols",
        Some(&carol_token),
        &[("if-match", &revision)],
        too_many.to_string(),
    )
    .await;
    assert_eq!(
        refused.error.as_deref(),
        Some("plan.limit_exceeded"),
        "{:?}",
        refused.json()
    );
    let not_deployed = json(
        &fixture,
        "POST",
        "/api/v1/spaces/carols/restart",
        &carol_token,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(not_deployed.error.as_deref(), Some("space.not_deployed"));

    // --- events: read forward in pages, and followed from an id ---
    let events = send(
        &fixture,
        "GET",
        "/api/v1/spaces/carols/events?limit=1",
        Some(&carol_token),
        &[],
        Body::empty(),
    )
    .await
    .json();
    let first_id = events["items"][0]["id"].as_str().unwrap().to_owned();
    assert!(events["next"].is_string(), "{events}");
    let following = send_streaming(
        &fixture,
        "/api/v1/spaces/carols/events?follow=true",
        &carol_token,
        Some(&first_id),
    )
    .await;
    assert!(!following.is_empty());
    assert!(
        following.iter().all(|id| *id > first_id),
        "{following:?} after {first_id}"
    );

    // --- deleting: only an owner, and then the name is free again ---
    let refused = send(
        &fixture,
        "DELETE",
        "/api/v1/spaces/carols",
        Some(&erin_token),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let deleted = send(
        &fixture,
        "DELETE",
        "/api/v1/spaces/carols",
        Some(&carol_token),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let gone = send(
        &fixture,
        "GET",
        "/api/v1/spaces/carols",
        Some(&carol_token),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    // The last administrator cannot be removed.
    let last = send(
        &fixture,
        "DELETE",
        "/api/v1/users/admin",
        Some(admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(last.status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_without_a_required_protection_serves_the_api_and_deploys_nothing() {
    // The `systemd` backend on a host where nothing established its
    // protections: no helper answers here.
    let fixture =
        fixture_with("allow_insecure_cookies = true\n[isolation]\nrequire = [\"fs_isolation\", \"resource_limits\"]")
            .await;
    let admin = fixture.admin.as_str();
    let status = send(
        &fixture,
        "GET",
        "/api/v1/admin/status",
        Some(admin),
        &[],
        Body::empty(),
    )
    .await
    .json();
    assert_eq!(status["backend"]["kind"], "systemd");
    assert_eq!(status["backend"]["ready"], false);
    let protections = status["backend"]["protections"].as_array().unwrap();
    assert_eq!(protections.len(), 6);
    for protection in protections {
        assert_eq!(protection["present"], false, "{protection}");
        let required =
            ["fs_isolation", "resource_limits"].contains(&protection["name"].as_str().unwrap());
        assert_eq!(protection["required"], required, "{protection}");
    }
    // A shortened `isolation.require` is itself something to be warned of.
    assert!(
        status["warnings"]
            .to_string()
            .contains("isolation.require does not list"),
        "{status}"
    );
    // The API serves: a space can be created. Nothing can be deployed to it.
    let made = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        admin,
        serde_json::json!({"name": "guarded", "type": "fastapi"}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let refused = json(
        &fixture,
        "POST",
        "/api/v1/spaces/guarded/deployments",
        admin,
        serde_json::json!({"bundle_id": DeploymentId::new().to_string()}),
    )
    .await;
    assert_eq!(
        (refused.status, refused.error.as_deref()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("isolation.protection_missing")
        )
    );
    let body = refused.json();
    assert_eq!(body["fault"], "operator");
    assert_eq!(
        body["detail"]["missing"],
        serde_json::json!(["fs_isolation", "resource_limits"])
    );
    assert!(body["message"].as_str().unwrap().contains("fs_isolation"));
    // Where content is isolated, a public space is not refused for the
    // backend's sake.
    let public = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        admin,
        serde_json::json!({"name": "open", "type": "fastapi", "visibility": "public"}),
    )
    .await;
    assert_eq!(public.status, StatusCode::CREATED, "{:?}", public.json());
}

/// Opens an event stream with `Last-Event-ID` and returns the ids of the
/// events that arrive within a moment.
async fn send_streaming(
    fixture: &Fixture,
    path: &str,
    token: &str,
    last: Option<&str>,
) -> Vec<String> {
    let mut request = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if let Some(last) = last {
        request = request.header("last-event-id", last);
    }
    let response = fixture
        .router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let mut body = response.into_body();
    let mut decoder = SseDecoder::new();
    let mut ids = Vec::new();
    // The stream stays open; what it has now comes at once.
    while let Ok(Some(Ok(frame))) = tokio::time::timeout(Duration::from_secs(2), body.frame()).await
    {
        if let Ok(data) = frame.into_data() {
            for event in decoder.push(&data).unwrap() {
                assert_eq!(event.event, "event");
                ids.push(event.id.unwrap());
            }
        }
    }
    ids
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_listener_picks_the_certificate_by_server_name_and_routes_by_host() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    listener::install_crypto_provider();
    let certs = tempfile::tempdir().unwrap();
    let mut roots = RootCertStore::empty();
    let mut ders = Vec::new();
    for (file, name) in [("hub", "localhost"), ("content", "*.apps.test")] {
        let made = rcgen::generate_simple_self_signed(vec![name.to_owned()]).unwrap();
        std::fs::write(certs.path().join(format!("{file}.pem")), made.cert.pem()).unwrap();
        std::fs::write(
            certs.path().join(format!("{file}.key")),
            made.key_pair.serialize_pem(),
        )
        .unwrap();
        roots.add(made.cert.der().clone()).unwrap();
        ders.push(made.cert.der().clone());
    }
    let extra = format!(
        "tls_cert = \"{0}/hub.pem\"\ntls_key = \"{0}/hub.key\"",
        certs.path().display()
    );
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let mut config = config(dir.path(), &extra);
    config.content.tls_cert = Some(certs.path().join("content.pem"));
    config.content.tls_key = Some(certs.path().join("content.key"));
    config.validate().unwrap();
    let tls = listener::tls_config(&config)
        .unwrap()
        .expect("TLS is configured");
    let app = startup::build(config, None).await.unwrap();
    let server = startup::server(&app);
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = tcp.local_addr().unwrap();
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(listener::serve(
        server,
        tcp,
        Some(tls),
        stopping,
        Duration::from_secs(5),
    ));

    let client = Arc::new(
        ClientConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth(),
    );
    let get = |name: &'static str, host: &'static str, path: &'static str| {
        let client = Arc::clone(&client);
        async move {
            let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
            let connector = tokio_rustls::TlsConnector::from(client);
            // The handshake fails unless the certificate is the one for
            // this name: each certificate names one of the two only.
            let mut stream = connector
                .connect(ServerName::try_from(name).unwrap(), tcp)
                .await
                .unwrap_or_else(|e| panic!("no TLS for {name}: {e}"));
            let presented: CertificateDer<'static> =
                stream.get_ref().1.peer_certificates().unwrap()[0].clone();
            let request =
                format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            let _ = stream.read_to_end(&mut answer).await;
            (presented, String::from_utf8_lossy(&answer).into_owned())
        }
    };
    let (cert, answer) = get("localhost", "localhost:8443", "/api/v1/meta").await;
    assert_eq!(cert, ders[0], "the Hub's certificate for the Hub's name");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.contains("strict-transport-security"), "{answer}");
    assert!(answer.contains("x-request-id"), "{answer}");
    let (cert, answer) = get("sales.apps.test", "sales.apps.test", "/").await;
    assert_eq!(cert, ders[1], "the content certificate for a space's name");
    // No such space: the proxy answers, not the API.
    assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
    assert!(!answer.contains("x-frame-options"), "{answer}");
    // A host that is neither gets no page of either.
    let (_, answer) = get("localhost", "elsewhere.example", "/api/v1/meta").await;
    assert!(answer.starts_with("HTTP/1.1 421"), "{answer}");
    // Over TLS no cookie is set without `Secure`, and the origin rule
    // holds on the wire as well.
    let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut stream = tokio_rustls::TlsConnector::from(Arc::clone(&client))
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    stream
        .write_all(
            b"POST /auth/signout HTTP/1.1\r\nHost: localhost:8443\r\nCookie: __Host-openseat_session=x\r\n\
              Origin: https://evil.example.com\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    assert!(answer.contains("auth.origin_refused"), "{answer}");

    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the listener stops when asked")
        .unwrap();
    // Nothing accepts any more.
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
}
