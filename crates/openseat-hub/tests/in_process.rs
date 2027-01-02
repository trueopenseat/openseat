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

/// The tests of this program are one process. A Hub's connections would
/// stay until it ends, and a database server has only so many.
impl Drop for Fixture {
    fn drop(&mut self) {
        let closed = tokio::time::timeout(Duration::from_secs(5), self.app.store.close());
        tokio::task::block_in_place(|| {
            let _ = tokio::runtime::Handle::current().block_on(closed);
        });
    }
}

fn config(dir: &std::path::Path, extra: &str) -> HubConfig {
    // `extra` is lines of `[server]`, optionally followed by an
    // `[isolation]` table. With that table the configuration names no
    // backend, which means the `systemd` one.
    let (server, isolation) = match extra.split_once("[isolation]") {
        Some((server, rest)) => (server, format!("[isolation]{rest}\n")),
        None => (extra, String::new()),
    };
    // On Postgres the configuration names `database.password_file`, a
    // credential file, which a Hub on the `process` backend refuses unless
    // its safeguards are lifted (C50): lifted there, as `common` does for
    // every Hub of the tests.
    let database = openseat_store::testing_postgres::database_table_for(dir);
    let backends = match (isolation.is_empty(), database.is_empty()) {
        (true, true) => "[[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
        (true, false) => {
            "[[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n\
             [safeguards]\nallow_unprotected = true\n"
        }
        (false, _) => "",
    };
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n{1}\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [limits]\nbundle_size = \"64KiB\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n{2}{3}",
        dir.display(),
        server,
        format_args!("{isolation}{backends}"),
        // On Postgres when `OPENSEAT_TEST_POSTGRES` names a server (5.1-C2).
        database,
    ))
    .map(|mut config| {
        // A Hub's lock is never in the machine's own `/run/openseat`,
        // where a `systemd` backend would put it (C116(3)).
        if !isolation.is_empty() {
            config.node.runtime_dir = Some(dir.join("lock"));
        }
        config
    })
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

async fn fixture_with(extra: &str) -> Fixture {
    fixture_changed(extra, |_| ()).await
}

/// As `fixture_with`, with the configuration changed after it is read.
async fn fixture_changed(extra: &str, change: impl FnOnce(&mut HubConfig)) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let mut config = config(dir.path(), extra);
    change(&mut config);
    let app = startup::build(config, None).await.unwrap();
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
        .replace("{value}", "an-alias")
        .replace("{integration}", "nothing-here")
        .replace("{galaxy}", "nothing-here")
        .replace("{space}", "nothing-here")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_of_the_api_is_mounted() {
    let fixture = fixture().await;
    // 48 of stage 1 and sign-in, the six of runs and outputs, the four
    // of addresses, the two of operator content types, and the eleven of
    // integrations and sources, the five of schedules, the four of
    // mail, and the three of stage 3b: the secrets batch, foreign bundles
    // and interpreters, the parameters of stage 3d, the list of
    // variants, the five of stage 4: backends and rebuilds, and the
    // image list of stage 4.3, and the seven of the follow switch and the
    // Hub socket's attachments, and the four of the dashboard: the
    // exchange and renewal of its token and the reviews, and those that
    // came after: the confirmation of a second node, the dashboard's
    // later reads, hooks and notifications, and the discovery of an
    // integration, the one token shown with what it gives, the list of
    // uploaded programs, the nine of galaxies, the nine of their
    // spaces, the eight of volumes, the list of the offers a galaxy
    // made and the clearing of a cache. The list is `ROUTES`.
    assert_eq!(ROUTES.len(), 149);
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
        // A `404` here is a handler saying that the made-up space, user,
        // deployment, integration or offer does not exist, in the API's own shape.
        if answer.status == StatusCode::NOT_FOUND {
            assert!(
                matches!(
                    answer.error.as_deref(),
                    Some(
                        "request.not_found"
                            | "integration.not_found"
                            | "galaxy.not_found"
                            | "offer.not_found"
                    )
                ),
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
async fn the_image_list_answers_an_administrator_and_nobody_else() {
    // Stage 4.3: the route exists from piece 4.3-D; piece 4.3-I built its
    // handler. An administrator gets the list (empty here: a `process`
    // backend runs nothing in an image); nobody else learns more.
    let fixture = fixture().await;
    let path = openseat_types::api::images::LIST.path;
    let answer = send(
        &fixture,
        "GET",
        path,
        Some(&fixture.admin),
        &[],
        Body::empty(),
    )
    .await;
    assert!(!answer.unrouted);
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.json());
    assert_eq!(answer.json(), serde_json::json!([]));
    let anonymous = send(&fixture, "GET", path, None, &[], Body::empty()).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    // Authorisation comes first: a signed-in user who is not an
    // administrator is refused, and learns nothing of the route.
    let made = json(
        &fixture,
        "POST",
        "/api/v1/users",
        &fixture.admin,
        serde_json::json!({"name": "carol", "role": "publisher"}),
    )
    .await;
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    let carol = token_for(&fixture.app, "carol", &otp, false).await;
    let refused = send(&fixture, "GET", path, Some(&carol), &[], Body::empty()).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.json()["code"], "auth.forbidden");
    // A rebuild by image is accepted since piece 4.3-I; an image no
    // backend configures is refused with its own code and the names.
    let by_image = json(
        &fixture,
        "POST",
        openseat_types::api::rebuilds::CREATE.path,
        &fixture.admin,
        serde_json::json!({"image": "default"}),
    )
    .await;
    assert_eq!(
        by_image.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        by_image.json()
    );
    assert_eq!(
        by_image.json()["code"],
        "backend.image_unknown",
        "{:?}",
        by_image.json()
    );
}

/// A space's container-side id is an internal identifier: an
/// administrator sees it, its owner does not (C125(8)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_administrator_sees_a_space_s_container_uid() {
    use openseat_store::repo::SpaceRepo;
    let fixture = fixture().await;
    let made = json(
        &fixture,
        "POST",
        "/api/v1/users",
        &fixture.admin,
        serde_json::json!({"name": "carol", "role": "publisher"}),
    )
    .await;
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    let carol = token_for(&fixture.app, "carol", &otp, false).await;
    let space = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &carol,
        serde_json::json!({"name": "carols", "type": "fastapi"}),
    )
    .await;
    assert_eq!(space.status, StatusCode::CREATED, "{:?}", space.json());
    assert!(space.json().get("container_uid").is_none());
    let id: openseat_types::id::SpaceId = space.json()["id"].as_str().unwrap().parse().unwrap();
    fixture
        .app
        .store
        .allocate_container_uid(id, 10_000, 10_000)
        .await
        .unwrap();
    let path = "/api/v1/spaces/carols";
    let owner = send(&fixture, "GET", path, Some(&carol), &[], Body::empty()).await;
    assert_eq!(owner.status, StatusCode::OK);
    assert!(
        owner.json().get("container_uid").is_none(),
        "{:?}",
        owner.json()
    );
    let admin = send(
        &fixture,
        "GET",
        path,
        Some(&fixture.admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(admin.status, StatusCode::OK);
    assert_eq!(admin.json()["container_uid"], 10_000, "{:?}", admin.json());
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
            // The dashboard's exchange of a code for a token: the code
            // in its body is the credential. Both answer 404 where the
            // dashboard is not enabled, as in this fixture.
            openseat_types::api::auth::DASHBOARD_TOKEN.path,
            openseat_types::api::auth::DASHBOARD_RENEW.path,
            // The CLI's sign-in through the browser: the caller has no
            // credential yet, and the device code is one.
            openseat_types::api::device::START.path,
            openseat_types::api::device::TOKEN.path,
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
    // A public space is not offered where content is not isolated. On
    // Postgres the safeguards are lifted (see `config`), so this is shown
    // on SQLite only.
    if openseat_store::testing_postgres::server().is_none() {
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
    }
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
    assert_eq!(
        names,
        [
            "elixir",
            "fastapi",
            "plumber",
            "quarto",
            "rmarkdown",
            "rust",
            "script-bash",
            "script-python",
            "script-r",
            "script-rust",
            "shiny-python",
            "shiny-r",
            "static",
            "streamlit"
        ]
    );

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
    // All or nothing (L3 of the second review): a title sent with settings
    // the deployer refuses is not stored either.
    let too_many = serde_json::json!({
        "title": "Not stored",
        "settings": {"capacity": {"max_instances": 100000}},
    });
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
    let after = send(
        &fixture,
        "GET",
        "/api/v1/spaces/carols",
        Some(&carol_token),
        &[],
        Body::empty(),
    )
    .await
    .json();
    assert_eq!(after["title"], "Carol's", "{after}");
    assert_eq!(after["revision"].to_string(), revision, "{after}");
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
    // No one removes their own account, the last administrator least of all.
    let last = send(
        &fixture,
        "DELETE",
        "/api/v1/users/admin",
        Some(admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(
        (last.status, last.error.as_deref()),
        (StatusCode::CONFLICT, Some("user.self_lockout"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_administrator_cannot_disable_demote_or_delete_themselves_whoever_else_is_one() {
    let fixture = fixture().await;
    let admin = fixture.admin.as_str();
    let change = |token: &str, name: &str, revision: i64, body: serde_json::Value| {
        let (fixture, token, name) = (&fixture, token.to_owned(), name.to_owned());
        async move {
            send(
                fixture,
                "PATCH",
                &format!("/api/v1/users/{name}"),
                Some(&token),
                &[("if-match", &revision.to_string())],
                body.to_string(),
            )
            .await
        }
    };
    let revision_of = |token: &str, name: &str| {
        let (fixture, token, name) = (&fixture, token.to_owned(), name.to_owned());
        async move {
            send(
                fixture,
                "GET",
                &format!("/api/v1/users/{name}"),
                Some(&token),
                &[],
                Body::empty(),
            )
            .await
            .json()["revision"]
                .as_i64()
                .unwrap()
        }
    };
    let own = |answer: &Answer| (answer.status, answer.error.clone());
    let refused = (StatusCode::CONFLICT, Some("user.self_lockout".to_owned()));
    // Alone, and then with a second administrator: the same refusals.
    for round in 0..2 {
        if round == 1 {
            let made = json(
                &fixture,
                "POST",
                "/api/v1/users",
                admin,
                serde_json::json!({"name": "boss", "role": "admin"}),
            )
            .await;
            assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
        }
        for body in [
            serde_json::json!({"disabled": true}),
            serde_json::json!({"role": "viewer"}),
            serde_json::json!({"role": "publisher", "email": "a@example.com"}),
        ] {
            let revision = revision_of(admin, "admin").await;
            let answer = change(admin, "admin", revision, body.clone()).await;
            assert_eq!(own(&answer), refused, "{body}");
        }
        let gone = send(
            &fixture,
            "DELETE",
            "/api/v1/users/admin",
            Some(admin),
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(own(&gone), refused);
    }
    // Nothing was written: the account is still an enabled administrator,
    // and what stays allowed is allowed: the same role, one's own email.
    let revision = revision_of(admin, "admin").await;
    let kept = change(
        admin,
        "admin",
        revision,
        serde_json::json!({"role": "admin", "disabled": false, "email": "a@example.com"}),
    )
    .await;
    assert_eq!(kept.status, StatusCode::OK, "{:?}", kept.json());
    assert_eq!(kept.json()["role"], "admin");
    assert_eq!(kept.json()["disabled"], false);
    // The same changes to the other administrator work.
    let revision = revision_of(admin, "boss").await;
    let demoted = change(
        admin,
        "boss",
        revision,
        serde_json::json!({"role": "viewer"}),
    )
    .await;
    assert_eq!(demoted.status, StatusCode::OK, "{:?}", demoted.json());
    let revision = revision_of(admin, "boss").await;
    let promoted = change(
        admin,
        "boss",
        revision,
        serde_json::json!({"role": "admin"}),
    )
    .await;
    assert_eq!(promoted.status, StatusCode::OK, "{:?}", promoted.json());
    let revision = revision_of(admin, "boss").await;
    let disabled = change(
        admin,
        "boss",
        revision,
        serde_json::json!({"disabled": true}),
    )
    .await;
    assert_eq!(disabled.status, StatusCode::OK, "{:?}", disabled.json());
    let deleted = send(
        &fixture,
        "DELETE",
        "/api/v1/users/boss",
        Some(admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_without_a_required_protection_serves_the_api_and_deploys_nothing() {
    // The `systemd` backend on a host where nothing established its
    // protections: no helper answers here.
    //
    // The runtime directory of this backend is `/run/openseat`, which
    // this user cannot make and no test may touch: the lock a Hub holds
    // (C93) is put in the test's own directory with `node.runtime_dir`
    // (C116(3)), as `config` does for every such Hub.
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
    // A TLS key on the `process` backend refuses the start unless the
    // safeguards are lifted (C50).
    config.safeguards.allow_unprotected = true;
    config.validate().unwrap();
    let tls = listener::tls_config(&config, &Default::default())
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

/// One sign-in over plain HTTP to a Hub that trusts `trusted` as proxies,
/// from a peer at 127.0.0.1 that says TLS ended in front of it. Returns
/// the whole answer.
async fn sign_in_behind(trusted: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let fixture = fixture_with(&format!("trusted_proxies = [\"{trusted}\"]")).await;
    let server = startup::server(&fixture.app);
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = tcp.local_addr().unwrap();
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(listener::serve(
        server,
        tcp,
        None,
        stopping,
        Duration::from_secs(5),
    ));
    let form = format!("username=admin&password={}", PASSWORD.replace(' ', "+"));
    let request = format!(
        "POST /auth/signin HTTP/1.1\r\nHost: localhost\r\nOrigin: https://localhost\r\n\
         X-Forwarded-Proto: https\r\nX-Forwarded-For: 203.0.113.9\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{form}",
        form.len()
    );
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the listener stops when asked")
        .unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_inside_a_trusted_range_is_believed_about_tls_and_one_outside_is_not() {
    // Inside the range: the Hub takes the request as HTTPS, so the origin
    // rule accepts the HTTPS origin and the session cookie is `Secure`.
    let inside = sign_in_behind("127.0.0.0/8").await;
    assert!(inside.starts_with("HTTP/1.1 303"), "{inside}");
    let cookie = inside
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
        .unwrap_or_else(|| panic!("no cookie: {inside}"));
    assert!(cookie.contains("Secure"), "{cookie}");
    // A single address is a range of one, and the same holds for it.
    let single = sign_in_behind("127.0.0.1").await;
    assert!(single.starts_with("HTTP/1.1 303"), "{single}");
    // Outside the range: the headers are discarded, the request is plain
    // HTTP, the HTTPS origin is not the Hub's, and no cookie is set.
    for range in ["10.0.0.0/8", "127.0.0.2/31", "2001:db8::/32"] {
        let outside = sign_in_behind(range).await;
        assert!(!outside.starts_with("HTTP/1.1 303"), "{range}: {outside}");
        assert!(
            !outside.to_ascii_lowercase().contains("set-cookie:"),
            "{range}: {outside}"
        );
    }
}

/// `GET /api/v1/meta` for the Hub's own host from a peer at 127.0.0.1 that
/// the Hub trusts as a proxy, with a client's `X-Forwarded-Host` that names
/// a host the Hub does not serve. `extra` is more of `[server]`.
async fn meta_with_a_forwarded_host(extra: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let fixture = fixture_with(&format!("trusted_proxies = [\"127.0.0.0/8\"]\n{extra}")).await;
    let server = startup::server(&fixture.app);
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = tcp.local_addr().unwrap();
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(listener::serve(
        server,
        tcp,
        None,
        stopping,
        Duration::from_secs(5),
    ));
    let request = "GET /api/v1/meta HTTP/1.1\r\nHost: localhost\r\n\
                   X-Forwarded-Host: not-served.example.org\r\nConnection: close\r\n\r\n";
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the listener stops when asked")
        .unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_proxys_forwarded_host_routes_the_request_unless_the_setting_says_to_ignore_it() {
    // Believed, as before the setting: the host is the client's claim.
    let believed = meta_with_a_forwarded_host("").await;
    assert!(believed.starts_with("HTTP/1.1 421"), "{believed}");
    let explicit = meta_with_a_forwarded_host("forwarded_host = true").await;
    assert!(explicit.starts_with("HTTP/1.1 421"), "{explicit}");
    // Ignored: the `Host` header alone routes, and the Hub answers.
    let ignored = meta_with_a_forwarded_host("forwarded_host = false").await;
    assert!(ignored.starts_with("HTTP/1.1 200"), "{ignored}");
}

// ------------------------------------------------ the API takes tokens only ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_api_refuses_the_session_cookie_which_only_the_pages_take() {
    let fixture = fixture().await;
    let client: IpAddr = [127, 0, 0, 1].into();
    let signed_in = fixture
        .app
        .auth
        .sign_in("admin", PASSWORD, client)
        .await
        .unwrap();
    let cookie = fixture
        .app
        .auth
        .cookies()
        .set(
            openseat_auth::session::CookieKind::Session,
            &signed_in.value,
            false,
        )
        .unwrap();
    let cookie = cookie.split(';').next().unwrap().to_owned();
    let origin = fixture.app.hub_origin.clone();

    // The session is good: the Hub's own page says who is signed in.
    let page = send(
        &fixture,
        "GET",
        "/",
        None,
        &[("cookie", &cookie)],
        Body::empty(),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&page.body).contains("<strong>admin</strong>"));

    // No route of the API takes it, with or without the Hub's own origin.
    for route in ROUTES {
        let open = [
            openseat_types::api::meta::GET.path,
            openseat_types::api::auth::TOKEN.path,
            openseat_types::api::auth::DASHBOARD_TOKEN.path,
            openseat_types::api::auth::DASHBOARD_RENEW.path,
            openseat_types::api::device::START.path,
            openseat_types::api::device::TOKEN.path,
        ]
        .contains(&route.path);
        if open {
            continue;
        }
        let path = concrete(route.path);
        let body = if route.method == Method::Get {
            ""
        } else {
            "{}"
        };
        for with_origin in [false, true] {
            let mut headers = vec![
                ("cookie", cookie.as_str()),
                ("content-type", "application/json"),
                ("if-match", "1"),
            ];
            if with_origin {
                headers.push(("origin", origin.as_str()));
            }
            let answer = send(&fixture, route.method.as_str(), &path, None, &headers, body).await;
            assert_eq!(
                (answer.status, answer.error.as_deref()),
                (StatusCode::UNAUTHORIZED, Some("auth.invalid_credentials")),
                "{} {} with only the session cookie",
                route.method,
                route.path
            );
        }
    }
    // The cookie beside a token adds nothing and takes nothing away.
    let me = send(
        &fixture,
        "GET",
        "/api/v1/users/me",
        Some(&fixture.admin),
        &[("cookie", &cookie)],
        Body::empty(),
    )
    .await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(me.json()["name"], "admin");
}

// ------------------------------------------------------- followed streams ----

/// A Hub that looks at its open streams five times a second.
async fn quick_fixture() -> Fixture {
    fixture_with(
        "allow_insecure_cookies = true\n[access]\ncache_ttl = \"200ms\"\nmax_stale = \"5s\"",
    )
    .await
}

async fn open_stream(fixture: &Fixture, path: &str, token: &str) -> axum::response::Response {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    fixture.router.clone().oneshot(request).await.unwrap()
}

/// Whether the stream ends by itself within `within`.
async fn ends(response: axum::response::Response, within: Duration) -> bool {
    let mut body = response.into_body();
    tokio::time::timeout(within, async {
        while let Some(frame) = body.frame().await {
            frame.unwrap();
        }
    })
    .await
    .is_ok()
}

/// Another token of the administrator: its value and its id.
async fn second_token(fixture: &Fixture) -> (String, String) {
    let made = json(
        fixture,
        "POST",
        "/api/v1/tokens",
        &fixture.admin,
        serde_json::json!({"label": "watcher", "scopes": ["read", "deploy"]}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let made = made.json();
    (
        made["value"].as_str().unwrap().to_owned(),
        made["id"].as_str().unwrap().to_owned(),
    )
}

async fn make_space(fixture: &Fixture, name: &str) {
    let made = json(
        fixture,
        "POST",
        "/api/v1/spaces",
        &fixture.admin,
        serde_json::json!({"name": name, "type": "fastapi"}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_that_names_a_role_this_hub_does_not_know_is_refused_and_changes_nothing() {
    let f = fixture().await;
    let made = json(
        &f,
        "POST",
        "/api/v1/users",
        &f.admin,
        serde_json::json!({"name": "bob", "role": "publisher"}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    make_space(&f, "demo").await;
    for role in ["log-reader", "unknown", "Viewer"] {
        let a = json(
            &f,
            "POST",
            "/api/v1/users",
            &f.admin,
            serde_json::json!({"name": "erin", "role": role}),
        )
        .await;
        assert_eq!(
            (a.status.as_u16(), a.error.as_deref()),
            (400, Some("role.not_found")),
            "{role}"
        );
    }
    let erin = send(
        &f,
        "GET",
        "/api/v1/users/erin",
        Some(&f.admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(erin.status, StatusCode::NOT_FOUND);
    let bob = send(
        &f,
        "GET",
        "/api/v1/users/bob",
        Some(&f.admin),
        &[],
        Body::empty(),
    )
    .await
    .json();
    let revision = bob["revision"].to_string();
    let patched = send(
        &f,
        "PATCH",
        "/api/v1/users/bob",
        Some(&f.admin),
        &[
            ("if-match", &revision),
            ("content-type", "application/json"),
        ],
        serde_json::json!({"role": "auditor"}).to_string(),
    )
    .await;
    assert_eq!(
        (patched.status.as_u16(), patched.error.as_deref()),
        (400, Some("role.not_found"))
    );
    let bob = send(
        &f,
        "GET",
        "/api/v1/users/bob",
        Some(&f.admin),
        &[],
        Body::empty(),
    )
    .await
    .json();
    assert_eq!(bob["role"], "publisher");
    assert_eq!(bob["revision"].to_string(), revision);

    let before = send(
        &f,
        "GET",
        "/api/v1/spaces/demo/access",
        Some(&f.admin),
        &[],
        Body::empty(),
    )
    .await
    .json();
    let revision = before["revision"].to_string();
    let put = send(
        &f,
        "PUT",
        "/api/v1/spaces/demo/access",
        Some(&f.admin),
        &[
            ("if-match", &revision),
            ("content-type", "application/json"),
        ],
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": "bob", "role": "auditor"}
        ]})
        .to_string(),
    )
    .await;
    assert_eq!(
        (put.status.as_u16(), put.error.as_deref()),
        (400, Some("role.not_found"))
    );
    let after = send(
        &f,
        "GET",
        "/api/v1/spaces/demo/access",
        Some(&f.admin),
        &[],
        Body::empty(),
    )
    .await
    .json();
    assert_eq!(after, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_stream_ends_soon_after_its_token_is_revoked() {
    let fixture = quick_fixture().await;
    make_space(&fixture, "watched").await;
    for path in [
        "/api/v1/spaces/watched/events?follow=true",
        "/api/v1/spaces/watched/logs?follow=true",
    ] {
        let (token, id) = second_token(&fixture).await;
        let stream = open_stream(&fixture, path, &token).await;
        assert_eq!(stream.status(), StatusCode::OK, "{path}");
        let kept = open_stream(&fixture, path, &fixture.admin).await;

        let revoked = send(
            &fixture,
            "DELETE",
            &format!("/api/v1/tokens/{id}"),
            Some(&fixture.admin),
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(revoked.status, StatusCode::NO_CONTENT, "{path}");
        assert!(
            ends(stream, Duration::from_secs(5)).await,
            "{path} goes on after its token was revoked"
        );
        // A stream whose token is good stays open through many checks.
        assert!(
            !ends(kept, Duration::from_secs(1)).await,
            "{path} ended though its token is good"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_stream_ends_soon_after_its_user_loses_access_to_the_space() {
    let fixture = quick_fixture().await;
    make_space(&fixture, "watched").await;
    let made = json(
        &fixture,
        "POST",
        "/api/v1/users",
        &fixture.admin,
        serde_json::json!({"name": "carol", "role": "publisher"}),
    )
    .await;
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    let carol = token_for(&fixture.app, "carol", &otp, false).await;

    let access = |rules: serde_json::Value| {
        let fixture = &fixture;
        async move {
            let now = send(
                fixture,
                "GET",
                "/api/v1/spaces/watched/access",
                Some(&fixture.admin),
                &[],
                Body::empty(),
            )
            .await
            .json();
            let revision = now["revision"].to_string();
            let put = send(
                fixture,
                "PUT",
                "/api/v1/spaces/watched/access",
                Some(&fixture.admin),
                &[("if-match", &revision)],
                serde_json::json!({"visibility": "private", "rules": rules}).to_string(),
            )
            .await;
            assert_eq!(put.status, StatusCode::OK, "{:?}", put.json());
        }
    };
    access(serde_json::json!([
        {"principal_kind": "user", "principal": "carol", "role": "collaborator"}
    ]))
    .await;

    let path = "/api/v1/spaces/watched/events?follow=true";
    let stream = open_stream(&fixture, path, &carol).await;
    assert_eq!(stream.status(), StatusCode::OK);
    // Demoted to a viewer, who may not read the events of a space.
    access(serde_json::json!([
        {"principal_kind": "user", "principal": "carol", "role": "viewer"}
    ]))
    .await;
    assert!(
        ends(stream, Duration::from_secs(5)).await,
        "the stream goes on for someone who is no longer a collaborator"
    );
    // And she cannot open it again.
    let again = open_stream(&fixture, path, &carol).await;
    assert_eq!(again.status(), StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_follows_a_bounded_number_of_streams_at_once() {
    let fixture = quick_fixture().await;
    make_space(&fixture, "watched").await;
    let path = "/api/v1/spaces/watched/events?follow=true";
    let most = openseat_hub::api::follow::MAX_FOLLOWS_PER_USER;
    let mut open = Vec::new();
    for n in 0..most {
        // Logs and events count together.
        let path = if n % 2 == 0 {
            path
        } else {
            "/api/v1/spaces/watched/logs?follow=true"
        };
        let stream = open_stream(&fixture, path, &fixture.admin).await;
        assert_eq!(stream.status(), StatusCode::OK, "stream {n}");
        open.push(stream);
    }
    let one_more = send(
        &fixture,
        "GET",
        path,
        Some(&fixture.admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(one_more.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(one_more.error.as_deref(), Some("auth.throttled"));
    assert!(
        one_more.json()["message"]
            .as_str()
            .unwrap()
            .contains("Close one")
    );
    // What is not followed is not counted.
    let read = send(
        &fixture,
        "GET",
        "/api/v1/spaces/watched/events",
        Some(&fixture.admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(read.status, StatusCode::OK);

    // A client that hangs up gives its place back.
    open.pop();
    let mut reopened = None;
    for _ in 0..50 {
        let stream = open_stream(&fixture, path, &fixture.admin).await;
        if stream.status() == StatusCode::OK {
            reopened = Some(stream);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(reopened.is_some(), "the place of a closed stream is free");
}

/// L4 of the review of 3d.1-B: a request for a run whose `params` names a
/// parameter twice is refused, naming the parameter and neither value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_request_that_names_a_parameter_twice_is_refused() {
    let fixture = fixture().await;
    make_space(&fixture, "demo").await;
    let answer = send(
        &fixture,
        "POST",
        "/api/v1/spaces/demo/runs",
        Some(&fixture.admin),
        &[("content-type", "application/json")],
        r#"{"params": {"day": "first-hidden", "day": "second-hidden"}}"#,
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.error.as_deref(), Some("params.invalid"));
    let text = String::from_utf8_lossy(&answer.body).into_owned();
    assert!(text.contains("`day`"), "{text}");
    assert!(!text.contains("hidden"), "{text}");
    // Each name once: the request goes on, and the space, which is no
    // job, refuses it for another reason.
    let answer = send(
        &fixture,
        "POST",
        "/api/v1/spaces/demo/runs",
        Some(&fixture.admin),
        &[("content-type", "application/json")],
        r#"{"params": {"day": "first-hidden"}}"#,
    )
    .await;
    assert_ne!(answer.error.as_deref(), Some("params.invalid"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebuilds_are_for_administrators_with_the_admin_scope_and_one_runs_at_a_time() {
    use openseat_store::model::RebuildRow;
    use openseat_store::repo::RebuildRepo;
    use openseat_types::api::rebuilds::RebuildState;
    use openseat_types::id::RebuildId;
    let fixture = fixture().await;
    let admin = fixture.admin.as_str();
    make_space(&fixture, "fresh").await;
    let some_id = RebuildId::new().to_string();

    // A publisher, and the administrator's token without `admin`, are
    // refused on the three routes.
    let made = json(
        &fixture,
        "POST",
        "/api/v1/users",
        admin,
        serde_json::json!({"name": "pat", "role": "publisher"}),
    )
    .await;
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    let publisher = token_for(&fixture.app, "pat", &otp, false).await;
    let (without_admin, _) = second_token(&fixture).await;
    for token in [publisher.as_str(), without_admin.as_str()] {
        for (method, path) in [
            ("POST", "/api/v1/admin/rebuilds".to_owned()),
            ("GET", format!("/api/v1/admin/rebuilds/{some_id}")),
            ("POST", format!("/api/v1/admin/rebuilds/{some_id}/cancel")),
        ] {
            let answer = json(
                &fixture,
                method,
                &path,
                token,
                serde_json::json!({"spaces": ["fresh"]}),
            )
            .await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
            assert_eq!(answer.error.as_deref(), Some("auth.forbidden"));
        }
    }
    assert!(fixture.app.store.running_rebuild().await.unwrap().is_none());

    // What is not a rebuild in place is refused.
    for (body, status, code) in [
        (
            serde_json::json!({}),
            StatusCode::BAD_REQUEST,
            "request.invalid",
        ),
        (
            serde_json::json!({"spaces": ["fresh"], "to_backend": "other"}),
            StatusCode::BAD_REQUEST,
            "request.invalid",
        ),
        (
            serde_json::json!({"spaces": ["fresh"], "allow_weaker": true}),
            StatusCode::BAD_REQUEST,
            "request.invalid",
        ),
        (
            serde_json::json!({"spaces": ["nowhere"]}),
            StatusCode::NOT_FOUND,
            "request.not_found",
        ),
        (
            serde_json::json!({"spaces": ["fresh"], "image": "default"}),
            StatusCode::BAD_REQUEST,
            "request.invalid",
        ),
    ] {
        let answer = json(
            &fixture,
            "POST",
            "/api/v1/admin/rebuilds",
            admin,
            body.clone(),
        )
        .await;
        assert_eq!(answer.status, status, "{body}: {:?}", answer.json());
        assert_eq!(answer.error.as_deref(), Some(code), "{body}");
    }
    let unknown = send(
        &fixture,
        "GET",
        &format!("/api/v1/admin/rebuilds/{some_id}"),
        Some(admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    // A space never deployed is listed as skipped, and the rebuild ends.
    let started = json(
        &fixture,
        "POST",
        "/api/v1/admin/rebuilds",
        admin,
        serde_json::json!({"spaces": ["fresh"]}),
    )
    .await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "{:?}", started.json());
    let started = started.json();
    assert_eq!(started["requested_by"], "admin");
    assert_eq!(started["spaces"][0]["space"], "fresh");
    assert_eq!(started["spaces"][0]["state"], "skipped");
    assert_eq!(
        started["spaces"][0]["reason"],
        "the space has no active version"
    );
    let path = format!("/api/v1/admin/rebuilds/{}", started["id"].as_str().unwrap());
    let mut state = String::new();
    for _ in 0..200 {
        let now = send(&fixture, "GET", &path, Some(admin), &[], Body::empty()).await;
        assert_eq!(now.status, StatusCode::OK);
        state = now.json()["state"].as_str().unwrap().to_owned();
        if state != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state, "finished");
    // The task that drives rebuilds takes up any row that is `running`
    // and every start or look wakes it: the row stored below would be its
    // to end, and the cancel would answer `finished` (order 009). The task
    // is held while the test works on the row.
    assert!(
        fixture.app.deployer.hold_rebuild_driver().await,
        "the task that drives rebuilds did not end"
    );

    // While one runs, another is refused; a cancel ends it.
    let now = fixture.app.now();
    let running = RebuildRow {
        id: RebuildId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        requested_by: None,
        state: RebuildState::Running,
        to_backend: None,
        allow_weaker: false,
        include_owner_integrations: false,
    };
    assert!(
        fixture
            .app
            .store
            .insert_rebuild(&running, &[])
            .await
            .unwrap()
    );
    let refused = json(
        &fixture,
        "POST",
        "/api/v1/admin/rebuilds",
        admin,
        serde_json::json!({"all": true}),
    )
    .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(refused.error.as_deref(), Some("rebuild.in_progress"));
    assert_eq!(refused.json()["detail"]["rebuild"], running.id.to_string());
    let cancelled = send(
        &fixture,
        "POST",
        &format!("/api/v1/admin/rebuilds/{}/cancel", running.id),
        Some(admin),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(cancelled.status, StatusCode::OK);
    assert_eq!(cancelled.json()["state"], "cancelled");
    fixture.app.deployer.release_rebuild_driver();
    let all = json(
        &fixture,
        "POST",
        "/api/v1/admin/rebuilds",
        admin,
        serde_json::json!({"all": true}),
    )
    .await;
    assert_eq!(all.status, StatusCode::ACCEPTED, "{:?}", all.json());
}

/// A Hub stopped and built again at once on its data directory, while a
/// clone of the first one's state lives on: the database's hold is given
/// up at the stop, not when the last clone goes (the lock fault of
/// `backends::nothing_of_a_space_falls_through_to_another_backend`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_stopped_is_built_again_at_once_while_a_clone_of_it_lives() {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let mut kept = Vec::new();
    for round in 0..5 {
        let app = startup::build(config(dir.path(), "allow_insecure_cookies = true"), None)
            .await
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
        startup::recover(&app).await.unwrap();
        app.dispatcher.shutdown();
        app.events.flush().await;
        app.holding.release(false).await;
        app.store.close().await;
        kept.push(app);
    }
}

/// [C93, C116] A Hub whose store was closed has stopped: the next Hub
/// built in the same process on the same data directory takes the
/// member's lock over, although the first Hub's values still exist and
/// it was not stopped in order. So do the test programs that close a
/// Hub's store and build the next (`backends`, `e2e_scheduler`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_whose_store_was_closed_does_not_keep_the_next_one_of_its_process_out() {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let first = startup::build(config(dir.path(), "allow_insecure_cookies = true"), None)
        .await
        .unwrap();
    startup::recover(&first).await.unwrap();
    // While the first has not stopped, a second is refused by the lock.
    let refused =
        match startup::build(config(dir.path(), "allow_insecure_cookies = true"), None).await {
            Ok(_) => panic!("two Hubs of one process hold one lock"),
            Err(why) => why.to_string(),
        };
    assert!(refused.contains("node.name_taken"), "{refused}");
    let mut kept = vec![first];
    for round in 0..3 {
        let last = kept.last().unwrap();
        last.dispatcher.shutdown();
        last.events.flush().await;
        last.store.close().await;
        let app = startup::build(config(dir.path(), "allow_insecure_cookies = true"), None)
            .await
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
        startup::recover(&app).await.unwrap();
        kept.push(app);
    }
}

/// AC0: a member of this release starts on a schema that a newer release
/// left with role keys this one does not know, and gives them no access.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_starts_on_a_schema_with_role_keys_it_does_not_know_and_gives_them_no_access() {
    use openseat_store::model::{Principal, note_unknown_role};
    use openseat_store::repo::{GroupRepo, SpaceRepo, UserRepo};
    use openseat_store::testing_roles::{self, KeyAt};
    const K1: &str = "galaxy-server";
    const K2: &str = "galaxy-space";
    const K3: &str = "galaxy-group";
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    // One of its spaces is public, which the `process` backend is refused
    // unless the safeguards are lifted. `config` lifts them on Postgres
    // only; this test is of the role keys and needs them lifted on both.
    let config = || {
        let mut config = config(dir.path(), "allow_insecure_cookies = true");
        config.safeguards.allow_unprotected = true;
        config
    };
    let app = startup::build(config(), None).await.unwrap();
    startup::recover(&app).await.unwrap();
    let otp = app.auth.init_admin("admin", None).await.unwrap().password;
    let admin = token_for(&app, "admin", &otp, true).await;
    let one = Fixture {
        router: api::router(Arc::clone(&app)),
        app: Arc::clone(&app),
        admin: admin.clone(),
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
    };
    let mut tokens = std::collections::BTreeMap::new();
    for name in ["carol", "dave", "olga"] {
        let made = json(
            &one,
            "POST",
            "/api/v1/users",
            &admin,
            serde_json::json!({"name": name, "role": "publisher"}),
        )
        .await;
        assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
        let otp = made.json()["one_time_password"]
            .as_str()
            .unwrap()
            .to_owned();
        tokens.insert(name, token_for(&app, name, &otp, false).await);
    }
    let olga = tokens["olga"].clone();
    let made = json(
        &one,
        "POST",
        "/api/v1/groups",
        &admin,
        serde_json::json!({"name": "auditors", "members": ["dave"]}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    for name in ["sales", "open", "shown"] {
        let made = json(
            &one,
            "POST",
            "/api/v1/spaces",
            &olga,
            serde_json::json!({"name": name, "type": "fastapi"}),
        )
        .await;
        assert_eq!(
            made.status,
            StatusCode::CREATED,
            "{name}: {:?}",
            made.json()
        );
    }
    let put_access = |space: &'static str, body: serde_json::Value| {
        let one = &one;
        let olga = olga.clone();
        async move {
            let now = send(
                one,
                "GET",
                &format!("/api/v1/spaces/{space}/access"),
                Some(&olga),
                &[],
                Body::empty(),
            )
            .await
            .json();
            let revision = now["revision"].to_string();
            let put = send(
                one,
                "PUT",
                &format!("/api/v1/spaces/{space}/access"),
                Some(&olga),
                &[
                    ("if-match", &revision),
                    ("content-type", "application/json"),
                ],
                body.to_string(),
            )
            .await;
            assert_eq!(put.status, StatusCode::OK, "{:?}", put.json());
        }
    };
    put_access(
        "sales",
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": "carol", "role": "viewer"},
            {"principal_kind": "group", "principal": "auditors", "role": "collaborator"}
        ]}),
    )
    .await;
    put_access(
        "open",
        serde_json::json!({"visibility": "all_users", "rules": []}),
    )
    .await;
    put_access(
        "shown",
        serde_json::json!({"visibility": "public", "rules": []}),
    )
    .await;

    // As a newer release would leave the database.
    let store = app.store.clone();
    let carol_id = store.user_by_name("carol").await.unwrap().unwrap().id;
    let auditors = store.group_by_name("auditors").await.unwrap().unwrap().id;
    let sales = store.space_by_name("sales").await.unwrap().unwrap().id;
    testing_roles::add_newer_schema(&store).await.unwrap();
    testing_roles::write_key(&store, KeyAt::User(carol_id), K1)
        .await
        .unwrap();
    let rule_of = |principal| KeyAt::Rule {
        space: sales,
        principal,
    };
    testing_roles::write_key(&store, rule_of(Principal::User(carol_id)), K2)
        .await
        .unwrap();
    testing_roles::write_key(&store, rule_of(Principal::Group(auditors)), K2)
        .await
        .unwrap();
    testing_roles::write_key(&store, KeyAt::GroupRole(auditors), K3)
        .await
        .unwrap();
    app.dispatcher.shutdown();
    app.events.flush().await;
    app.store.close().await;
    drop(one);

    // A Hub of this release starts on that schema.
    let app = startup::build(config(), None).await.unwrap();
    startup::recover(&app).await.unwrap();
    let two = Fixture {
        router: api::router(Arc::clone(&app)),
        app: Arc::clone(&app),
        admin: admin.clone(),
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
    };
    let get = |path: &'static str, token: String| {
        let two = &two;
        async move { send(two, "GET", path, Some(&token), &[], Body::empty()).await }
    };
    // carol signs in again, with her password.
    let client: IpAddr = [127, 0, 0, 1].into();
    let carol = app
        .auth
        .exchange_password(
            &TokenRequest {
                username: "carol".into(),
                password: PASSWORD.into(),
                label: "again".into(),
                admin: false,
                provider: None,
            },
            client,
        )
        .await
        .unwrap()
        .token;
    let me = get("/api/v1/users/me", carol.clone()).await;
    assert_eq!(me.status, StatusCode::OK, "{:?}", me.json());
    assert_eq!(me.json()["role"], "unknown");
    assert_eq!(
        get("/api/v1/spaces/sales", carol.clone()).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get("/api/v1/spaces/open", carol.clone()).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get("/api/v1/spaces/shown", carol.clone()).await.status,
        StatusCode::OK
    );
    let made = json(
        &two,
        "POST",
        "/api/v1/spaces",
        &carol,
        serde_json::json!({"name": "carols", "type": "fastapi"}),
    )
    .await;
    assert_eq!(
        (made.status, made.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("auth.forbidden"))
    );
    assert_eq!(
        get("/api/v1/users", carol.clone()).await.status,
        StatusCode::FORBIDDEN
    );
    // dave: the group's rule and the group's role give nothing.
    let dave = tokens["dave"].clone();
    assert_eq!(
        get("/api/v1/spaces/sales", dave).await.status,
        StatusCode::NOT_FOUND
    );
    // olga: her ownership still counts, and the rules show as unknown.
    let rules = get("/api/v1/spaces/sales/access", olga.clone()).await;
    assert_eq!(rules.status, StatusCode::OK, "{:?}", rules.json());
    let shown = rules.json();
    let listed = shown["rules"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|r| r["role"] == "unknown"), "{shown}");
    let revision = shown["revision"].to_string();
    let back = send(
        &two,
        "PUT",
        "/api/v1/spaces/sales/access",
        Some(&olga),
        &[
            ("if-match", &revision),
            ("content-type", "application/json"),
        ],
        serde_json::json!({"visibility": shown["visibility"], "rules": shown["rules"]}).to_string(),
    )
    .await;
    assert_eq!(
        (back.status.as_u16(), back.error.as_deref()),
        (400, Some("role.not_found"))
    );
    let store = app.store.clone();
    for principal in [Principal::User(carol_id), Principal::Group(auditors)] {
        assert_eq!(
            testing_roles::stored_key(
                &store,
                KeyAt::Rule {
                    space: sales,
                    principal
                }
            )
            .await
            .unwrap()
            .as_deref(),
            Some(K2)
        );
    }
    assert_eq!(
        get("/api/v1/spaces/sales", olga.clone()).await.status,
        StatusCode::OK
    );
    // The administrator sees the account as unknown, and the group.
    let users = get("/api/v1/users", admin.clone()).await;
    assert_eq!(users.status, StatusCode::OK);
    let users = users.json();
    let carol_row = users["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["name"] == "carol")
        .unwrap();
    assert_eq!(carol_row["role"], "unknown");
    assert_eq!(
        get("/api/v1/groups/auditors", admin.clone()).await.status,
        StatusCode::OK
    );
    let carol_now = get("/api/v1/users/carol", admin.clone()).await.json();
    let revision = carol_now["revision"].to_string();
    let patched = send(
        &two,
        "PATCH",
        "/api/v1/users/carol",
        Some(&admin),
        &[
            ("if-match", &revision),
            ("content-type", "application/json"),
        ],
        serde_json::json!({"email": "carol@example.test"}).to_string(),
    )
    .await;
    assert_eq!(patched.status, StatusCode::OK, "{:?}", patched.json());
    assert_eq!(
        testing_roles::stored_key(&store, KeyAt::User(carol_id))
            .await
            .unwrap()
            .as_deref(),
        Some(K1)
    );
    assert!(!note_unknown_role("server", K1));
    assert!(!note_unknown_role("space", K2));
    // This release never reads `groups.server_role`:
    assert!(note_unknown_role("server", K3));
}

/// [C93, C116] A Hub that is dropped with its runtime, without an
/// orderly stop, lets go of the member's lock and of its database: the
/// next Hub of the process starts.
#[test]
fn a_hub_dropped_with_its_runtime_keeps_neither_the_lock_nor_the_database() {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    for round in 0..3 {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let app = runtime
            .block_on(async {
                let app = startup::build(config(dir.path(), "allow_insecure_cookies = true"), None)
                    .await?;
                startup::recover(&app).await.unwrap();
                Ok::<_, String>(app)
            })
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
        drop(runtime);
        drop(app);
    }
}

/// [C93, C116] A start that is refused part-way, after it took the
/// member's lock, joined and set its deployer up, keeps neither the lock
/// nor the database: the next start in the same process, on the same
/// data directory and with the runtime still running, is not refused by
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_refused_part_way_keeps_neither_the_lock_nor_the_database() {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    for round in 0..3 {
        // A file the integrations read late in the start, after the
        // deployer's gate and the steps of a rejoin were set.
        let mut refused = config(dir.path(), "allow_insecure_cookies = true");
        refused.integrations.ca_file = Some(dir.path().join("no-such-ca.pem"));
        let why = match startup::build(refused, None).await {
            Ok(_) => panic!("round {round}: a Hub started without its CA file"),
            Err(why) => why.to_string(),
        };
        assert!(why.contains("integrations.ca_file"), "round {round}: {why}");
    }
    let app = startup::build(config(dir.path(), "allow_insecure_cookies = true"), None)
        .await
        .unwrap_or_else(|e| panic!("the start after the refused ones: {e}"));
    startup::recover(&app).await.unwrap();
}

// -------------------------------------------------- spaces of a galaxy ----

/// The space `name` given to the galaxy `analytics`, as a node of a newer
/// release would, and where it is wanted, one with an owner nobody knows.
async fn give_to_analytics(fixture: &Fixture, name: &str) {
    use openseat_store::repo::SpaceRepo;
    use openseat_store::testing_galaxies as newer;
    let store = &fixture.app.store;
    let space = store.space_by_name(name).await.unwrap().unwrap();
    let galaxy = openseat_types::id::GalaxyId::new();
    newer::add_newer_schema(store).await.unwrap();
    newer::insert_galaxy(store, galaxy, "analytics")
        .await
        .unwrap();
    newer::give_to_galaxy(store, space.id, galaxy)
        .await
        .unwrap();
}

/// `GET /` of the address of a space over the Hub's own listener, with the
/// token in `X-OpenSeat-Auth`: the head and the body.
async fn open_address(fixture: &Fixture, host: &str, token: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = startup::server(&fixture.app);
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = tcp.local_addr().unwrap();
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(listener::serve(
        server,
        tcp,
        None,
        stopping,
        Duration::from_secs(5),
    ));
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {host}\r\nX-OpenSeat-Auth: {token}\r\nAccept: text/html\r\n\
         Connection: close\r\n\r\n"
    );
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the listener stops when asked")
        .unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_galaxys_space_is_shown_and_one_of_an_unknown_owner_is_not_served() {
    let fixture = fixture().await;
    for name in ["ingest", "sales", "board"] {
        make_space(&fixture, name).await;
    }
    give_to_analytics(&fixture, "ingest").await;
    {
        use openseat_store::repo::SpaceRepo;
        let store = &fixture.app.store;
        let board = store.space_by_name("board").await.unwrap().unwrap();
        openseat_store::testing_galaxies::write_owners(store, board.id, None, None)
            .await
            .unwrap();
    }
    let get = async |path: &str| {
        let answer = send(&fixture, "GET", path, Some(&fixture.admin), &[], "").await;
        assert_eq!(answer.status, StatusCode::OK, "{path}");
        answer.json()
    };
    let one = get("/api/v1/spaces/ingest").await;
    let list = get("/api/v1/spaces").await;
    let of = |name: &str| {
        let items = list["items"].as_array().unwrap();
        let found = items.iter().find(|item| item["name"] == name);
        found.unwrap().clone()
    };
    for shown in [&one, &of("ingest")] {
        assert_eq!(shown["owner"], "galaxy:analytics", "{shown}");
        assert_eq!(shown["owner_kind"], "galaxy", "{shown}");
        assert_eq!(shown["galaxy"], "analytics", "{shown}");
        assert!(shown["owner_approval"].is_null(), "{shown}");
        assert!(shown["owner_id"].is_null(), "{shown}");
    }
    let sales = of("sales");
    assert_eq!(sales["owner"], "admin");
    assert_eq!(sales["owner_kind"], "user");
    assert!(sales["galaxy"].is_null());

    // `?owner=` names an account, and no account owns the space.
    let me = get("/api/v1/users/me").await["id"].clone();
    for owner in ["admin", me.as_str().unwrap()] {
        let owned = get(&format!("/api/v1/spaces?owner={owner}")).await;
        let names: Vec<_> = owned["items"].as_array().unwrap().iter().collect();
        assert!(names.iter().all(|s| s["name"] == "sales"), "{owned}");
    }
    for owner in ["galaxy:analytics", "analytics"] {
        let path = format!("/api/v1/spaces?owner={owner}");
        let answer = send(&fixture, "GET", &path, Some(&fixture.admin), &[], "").await;
        let empty = answer.status.is_success()
            && answer.json()["items"].as_array().is_some_and(Vec::is_empty);
        assert!(!answer.status.is_success() || empty, "{path}");
    }

    // The address of the other: the error page, and no node is named to go to.
    let answer = open_address(&fixture, "board.apps.test", &fixture.admin).await;
    let head = answer
        .split("\r\n\r\n")
        .next()
        .unwrap()
        .to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 503"), "{answer}");
    assert!(!head.contains("\r\nlocation:"), "{answer}");
    assert!(
        answer.contains("an owner this node cannot read"),
        "{answer}"
    );
    // An account's space and a galaxy's, never deployed, are answered alike.
    for host in ["sales.apps.test", "ingest.apps.test"] {
        let answer = open_address(&fixture, host, &fixture.admin).await;
        assert!(
            !answer.contains("an owner this node cannot read"),
            "{answer}"
        );
        let status = answer.lines().next().unwrap();
        assert!(status.contains(" 404 "), "{host}: {status}");
    }
    // Who may not open the space learns nothing of it.
    let answer = open_address(&fixture, "board.apps.test", "not-a-token").await;
    assert!(
        !answer.contains("an owner this node cannot read"),
        "{answer}"
    );
}

/// A `tar.gz` of a project file and `main.py`.
fn small_archive(main: &str) -> Vec<u8> {
    let project = "schema_version = 1\n[space]\nname = \"a\"\ntype = \"fastapi\"\n";
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(gz);
    for (path, text) in [("openseat.toml", project), ("main.py", main)] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// A space whose owner is no longer known when an upload to it ends: the
/// store refuses the bundle, and nothing of the upload stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_to_a_space_of_an_owner_unknown_meanwhile_leaves_nothing() {
    uploads_to_a_space_given_away_meanwhile(false).await;
}

/// A space that comes to a galaxy before an upload to it ends keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_to_a_space_that_comes_to_a_galaxy_meanwhile_is_kept() {
    uploads_to_a_space_given_away_meanwhile(true).await;
}

/// One upload of new content and one that brings back the files of a stored
/// bundle, while the space gets another owner.
async fn uploads_to_a_space_given_away_meanwhile(to_a_galaxy: bool) {
    use openseat_store::repo::{DeploymentRepo, SpaceRepo};
    use openseat_store::testing_galaxies as newer;
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture().await;
    let path = "/api/v1/spaces/ingest/bundles";
    make_space(&fixture, "ingest").await;
    let store = &fixture.app.store;
    newer::add_newer_schema(store).await.unwrap();
    let space = store.space_by_name("ingest").await.unwrap().unwrap().id;
    let known = small_archive("known = 1\n");
    let first = send(
        &fixture,
        "POST",
        path,
        Some(&fixture.admin),
        &[],
        known.clone(),
    )
    .await;
    assert_eq!(first.status, StatusCode::CREATED);
    // Its files are gone, as the retention leaves a bundle nothing uses: an
    // upload of the same content would bring them back.
    let stored = store.list_bundles(space).await.unwrap();
    let dir = fixture.app.deployer.bundles().path(space, stored[0].id);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let (given, _) = tokio::sync::watch::channel(false);
    let upload = async |archive: Vec<u8>| {
        let (parts, body) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(1);
        let half = archive.len() / 2;
        let (begin, end) = (archive[..half].to_vec(), archive[half..].to_vec());
        let feed = async {
            parts.send(Ok(begin)).await.unwrap();
            // Taken once the route has begun, after its own check.
            drop(parts.reserve().await.unwrap());
            given.subscribe().wait_for(|given| *given).await.unwrap();
            parts.send(Ok(end)).await.unwrap();
            drop(parts);
        };
        let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(body));
        let sent = send(&fixture, "POST", path, Some(&fixture.admin), &[], body);
        tokio::join!(sent, feed).0
    };
    let give = async {
        while given.receiver_count() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if to_a_galaxy {
            give_to_analytics(&fixture, "ingest").await;
        } else {
            newer::write_owners(store, space, None, None).await.unwrap();
        }
        given.send(true).unwrap();
    };
    let (new, again, ()) = tokio::join!(upload(small_archive("new = 1\n")), upload(known), give);
    let left: Vec<_> = std::fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    let of = |answer: &Answer| (answer.status.as_u16(), answer.error.clone());
    if to_a_galaxy {
        assert_eq!((of(&new), of(&again)), ((201, None), (200, None)));
        assert_eq!(left.len(), 2, "{left:?}");
        assert_eq!(store.list_bundles(space).await.unwrap().len(), 2);
        return;
    }
    let refused = (503, Some("node.space_elsewhere".to_owned()));
    assert_eq!((of(&new), of(&again)), (refused.clone(), refused));
    assert_eq!(left, Vec::<std::ffi::OsString>::new());
    assert_eq!(store.list_bundles(space).await.unwrap(), stored);
}

/// A galaxy whose name is not stored is shown by its id, and an owner that
/// cannot be read as an empty name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_without_a_name_is_shown_without_one() {
    use openseat_store::repo::SpaceRepo;
    use openseat_store::testing_galaxies as newer;
    let fixture = fixture().await;
    make_space(&fixture, "board").await;
    let store = &fixture.app.store;
    let board = store.space_by_name("board").await.unwrap().unwrap();
    newer::add_newer_schema(store).await.unwrap();
    newer::write_owners(store, board.id, None, None)
        .await
        .unwrap();
    let path = "/api/v1/spaces/board";
    let answer = send(&fixture, "GET", path, Some(&fixture.admin), &[], "").await;
    assert_eq!(answer.status, StatusCode::OK);
    let shown = answer.json();
    assert_eq!(shown["owner"], "", "{shown}");
    assert_eq!(shown["owner_kind"], "unknown", "{shown}");
    assert!(shown["galaxy"].is_null(), "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_lists_accounts_named_like_a_galaxy() {
    use openseat_store::repo::UserRepo;
    let fixture = fixture().await;
    let lines = async || {
        let (text, _) = openseat_hub::check::report(&fixture.app.config).await;
        let found: Vec<String> = text
            .lines()
            .filter(|line| line.contains("galaxy:"))
            .map(str::to_owned)
            .collect();
        (found, text)
    };
    let (found, text) = lines().await;
    assert_eq!(found, Vec::<String>::new(), "{text}");
    // As a release before galaxies let it be made.
    let mut user = openseat_store::conformance::user("galaxy:x");
    user.email = None;
    fixture.app.store.insert_user(&user).await.unwrap();
    for name in ["galaxy", "galaxy-x"] {
        let user = openseat_store::conformance::user(name);
        fixture.app.store.insert_user(&user).await.unwrap();
    }
    let (found, text) = lines().await;
    assert_eq!(found.len(), 1, "{text}");
    assert!(
        found[0].starts_with("accounts: WARNING:") && found[0].contains("`galaxy:x`"),
        "{text}"
    );
}

/// A node of an older release does not know that these names are kept for
/// the addresses of a galaxy's spaces (GX-77), so `check` names them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_lists_names_that_begin_with_a_galaxys_name() {
    let fixture = fixture().await;
    let lines = async || {
        let (text, _) = openseat_hub::check::report(&fixture.app.config).await;
        let found: Vec<String> = text
            .lines()
            .filter(|line| line.starts_with("names:"))
            .map(str::to_owned)
            .collect();
        (found, text)
    };
    for name in ["analytics--x", "analytics-y"] {
        make_space(&fixture, name).await;
    }
    let (found, text) = lines().await;
    assert_eq!(found, Vec::<String>::new(), "{text}");
    let store = &fixture.app.store;
    let id = openseat_types::id::GalaxyId::new();
    openseat_store::testing_galaxies::insert_galaxy(store, id, "analytics")
        .await
        .unwrap();
    let (found, text) = lines().await;
    assert_eq!(found.len(), 1, "{text}");
    assert!(
        found[0].starts_with("names: WARNING:") && found[0].contains("`analytics--x`"),
        "{text}"
    );
}

// ------------------------------------------------------- uploaded programs

/// A Hub with the switch `rust.allow_binary` on or off.
async fn fixture_with_switch(on: bool) -> Fixture {
    fixture_changed("allow_insecure_cookies = true", |config| {
        config.rust.allow_binary = on;
    })
    .await
}

/// An account of this server role, by its token: every scope but `admin`.
async fn account(fixture: &Fixture, name: &str, role: &str) -> String {
    let body = serde_json::json!({"name": name, "role": role});
    let made = json(fixture, "POST", "/api/v1/users", &fixture.admin, body).await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    token_for(&fixture.app, name, &otp, false).await
}

/// A custom role with these permissions, by its key.
async fn custom_role(fixture: &Fixture, kind: &str, name: &str, permissions: &[&str]) -> String {
    let body = serde_json::json!({"kind": kind, "name": name, "permissions": permissions});
    let made = json(fixture, "POST", "/api/v1/roles", &fixture.admin, body).await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    made.json()["key"].as_str().unwrap().to_owned()
}

/// Gives the account the role in the space.
async fn give(fixture: &Fixture, space: &str, user: &str, role: &str) {
    use openseat_store::model::{AccessRule, Principal, SpaceRole};
    use openseat_store::repo::{AccessRepo, SpaceRepo, UserRepo};
    let store = &fixture.app.store;
    let rule = AccessRule {
        created_at: 0,
        space_id: store.space_by_name(space).await.unwrap().unwrap().id,
        principal: Principal::User(store.user_by_name(user).await.unwrap().unwrap().id),
        role: SpaceRole::parse(role).unwrap(),
        galaxy_bound: false,
    };
    store.put_access_rule(&rule).await.unwrap();
}

/// A token of the account that holds these entries alone.
async fn entry_token(fixture: &Fixture, token: &str, entries: &[&str]) -> String {
    let body = serde_json::json!({"label": "entries", "scopes": entries});
    let made = json(fixture, "POST", "/api/v1/tokens", token, body).await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    made.json()["value"].as_str().unwrap().to_owned()
}

async fn get(fixture: &Fixture, token: &str, path: &str) -> Answer {
    send(fixture, "GET", path, Some(token), &[], "").await
}

fn rust_space(name: &str) -> serde_json::Value {
    serde_json::json!({"name": name, "type": "rust"})
}

/// The plan of a service with this environment.
fn plan_with(environment: serde_json::Value) -> openseat_types::plan::VersionPlan {
    use openseat_types::plan::VersionPlan;
    let VersionPlan::Service(mut plan) = VersionPlan::placeholder() else {
        panic!("a service")
    };
    plan.environment = serde_json::from_value(environment).unwrap();
    VersionPlan::Service(plan)
}

/// What the Hub stores of an uploaded program that it checked.
fn uploaded() -> serde_json::Value {
    serde_json::json!({"kind": "prebuilt_binary", "path": "dist/hello", "checked": {
        "sha256": "ab".repeat(32), "size": 1024, "arch": "x86_64",
        "linking": "dynamic", "glibc": "2.34",
    }})
}

/// The same as a version of the API says it.
fn shown_uploaded() -> serde_json::Value {
    serde_json::json!({"kind": "uploaded", "sha256": "ab".repeat(32), "size": 1024,
        "arch": "x86_64", "linking": "dynamic", "glibc": "2.34"})
}

fn built() -> serde_json::Value {
    serde_json::json!({"kind": "rust_cargo", "lockfile": "Cargo.lock", "bin": "hello",
        "profile": "release"})
}

fn mix() -> serde_json::Value {
    serde_json::json!({"kind": "elixir_mix", "lockfile": "mix.lock"})
}

/// Stores a version of the space for each plan and interpreter version, each
/// deployed by the account, and makes the last one the active one.
async fn versions(
    fixture: &Fixture,
    space: &str,
    by: &str,
    of: Vec<(openseat_types::plan::VersionPlan, Option<&str>)>,
) {
    use openseat_store::conformance::{bundle, deployment, environment, version};
    use openseat_store::model::EnvironmentKind;
    use openseat_store::repo::{DeploymentRepo, EnvironmentRepo, SpaceRepo, UserRepo};
    use openseat_types::plan::EnvironmentPlan;
    let store = &fixture.app.store;
    let mut space = store.space_by_name(space).await.unwrap().unwrap();
    let by = store.user_by_name(by).await.unwrap().unwrap();
    let bundle = bundle(&space, &"a".repeat(64));
    store.insert_bundle(&bundle).await.unwrap();
    for (plan, interpreter) in of {
        let mut made = version(&bundle);
        if let Some(EnvironmentPlan::PrebuiltBinary { .. }) = plan.environment() {
            // The program of the space, which its versions name.
            let mut row = environment(&made.id.to_string());
            row.kind = EnvironmentKind::PrebuiltBinary;
            row.private_space_id = Some(space.id);
            store.insert_environment(&row).await.unwrap();
            made.environment_id = Some(row.id);
            made.backend = Some("testing".to_owned());
        }
        made.plan = plan;
        made.interpreter_version = interpreter.map(str::to_owned);
        store.insert_version(&made).await.unwrap();
        let mut row = deployment(&bundle, &by);
        row.state = openseat_store::model::DeploymentState::Succeeded;
        row.version_id = Some(made.id);
        row.finished_at = Some(row.created_at);
        store.lock_space(&row).await.unwrap();
        space.active_version_id = Some(made.id);
    }
    store.update_space(&space).await.unwrap();
}

/// The spaces a page of `GET /admin/binaries` names, and its `next`.
async fn binaries(fixture: &Fixture, token: &str, query: &str) -> (Vec<String>, Option<String>) {
    let answer = get(fixture, token, &format!("/api/v1/admin/binaries{query}")).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.json());
    let said = answer.json();
    let names = said["items"].as_array().unwrap().iter();
    let names = names.map(|p| p["space"].as_str().unwrap().to_owned());
    (names.collect(), said["next"].as_str().map(str::to_owned))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_says_built_or_uploaded() {
    let fixture = fixture().await;
    make_space(&fixture, "sales").await;
    let python = openseat_types::plan::VersionPlan::placeholder();
    // One that a restored database claims was never checked.
    let unchecked = serde_json::json!({"kind": "prebuilt_binary", "path": "dist/hello"});
    let of = vec![
        (python, Some("3.13.1")),
        (plan_with(built()), Some("1.97.0")),
        (plan_with(uploaded()), Some("")),
        (plan_with(unchecked), Some("")),
        (plan_with(mix()), Some("1.18.4 (Erlang/OTP 27.3.4)")),
        // As it was stored before both were, and not at all.
        (plan_with(mix()), Some("1.18.4")),
        (plan_with(mix()), None),
    ];
    versions(&fixture, "sales", "admin", of).await;
    let said = get(&fixture, &fixture.admin, "/api/v1/spaces/sales/versions").await;
    let said = said.json();
    // Newest first.
    let item = |number: usize| &said["items"][7 - number];
    assert!(item(1).get("program").is_none(), "{said}");
    assert_eq!(item(1)["interpreter_version"], "3.13.1");
    assert_eq!(
        item(2)["program"],
        serde_json::json!({"kind": "built", "toolchain": "1.97.0"})
    );
    assert_eq!(item(3)["program"], shown_uploaded());
    // There is none, and no empty text stands for it.
    assert!(item(3)["interpreter_version"].is_null(), "{said}");
    assert!(item(4).get("program").is_none(), "{said}");
    let elixir = |elixir: Option<&str>, otp: Option<&str>| serde_json::json!({"kind": "elixir", "elixir": elixir, "otp": otp});
    assert_eq!(item(5)["program"], elixir(Some("1.18.4"), Some("27.3.4")));
    // For a client that knows no such program.
    assert_eq!(item(5)["interpreter_version"], "1.18.4 (Erlang/OTP 27.3.4)");
    assert_eq!(item(6)["program"], elixir(Some("1.18.4"), None));
    assert_eq!(item(7)["program"], elixir(None, None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_of_programs_needs_status_and_names_only_spaces_one_may_open() {
    use openseat_store::repo::UserRepo;
    let fixture = fixture().await;
    let _ = account(&fixture, "pub-owner", "publisher").await;
    for name in ["sales", "ingest", "python", "was"] {
        make_space(&fixture, name).await;
    }
    let up = || (plan_with(uploaded()), Some(""));
    let python = || (openseat_types::plan::VersionPlan::placeholder(), None);
    versions(&fixture, "sales", "pub-owner", vec![python(), up()]).await;
    versions(&fixture, "ingest", "admin", vec![up()]).await;
    versions(&fixture, "python", "admin", vec![python()]).await;
    // Its uploaded program is a version it keeps and does not serve.
    versions(&fixture, "was", "admin", vec![up(), python()]).await;

    let admin = fixture.admin.as_str();
    let answer = get(&fixture, admin, "/api/v1/admin/binaries").await;
    assert_eq!(answer.status, StatusCode::OK);
    let said = answer.json();
    assert_eq!(said["items"].as_array().unwrap().len(), 2, "{said}");
    let sales = &said["items"][1];
    assert_eq!(sales["space"], "sales", "{said}");
    assert_eq!(sales["version"], 2, "{said}");
    assert_eq!(sales["program"], shown_uploaded());
    assert_eq!(sales["deployed_by"], "pub-owner", "{said}");
    assert!(sales["deployed_at"].is_string(), "{said}");
    // In pages, by name.
    let first = binaries(&fixture, admin, "?limit=1").await;
    assert_eq!(first, (vec!["ingest".into()], Some("ingest".into())));
    let second = binaries(&fixture, admin, "?limit=1&after=ingest").await;
    assert_eq!(second, (vec!["sales".into()], None));

    // It needs `server.status.read`, and names a space only to who may open
    // it, by the account and by the token.
    let viewer = account(&fixture, "vwr", "viewer").await;
    let refused = get(&fixture, &viewer, "/api/v1/admin/binaries").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let _ = account(&fixture, "status-reader", "viewer").await;
    let key = custom_role(&fixture, "server", "status", &["server.status.read"]).await;
    let store = &fixture.app.store;
    let mut user = store.user_by_name("status-reader").await.unwrap().unwrap();
    user.role = openseat_store::model::ServerRole::parse(&key).unwrap();
    store.update_user(&user).await.unwrap();
    fixture.app.auth.cache().invalidate_user(user.id);
    let reader = fixture
        .app
        .auth
        .exchange_password(
            &TokenRequest {
                username: "status-reader".to_owned(),
                password: PASSWORD.to_owned(),
                label: "admin".to_owned(),
                admin: true,
                provider: None,
            },
            [127, 0, 0, 1].into(),
        )
        .await
        .unwrap()
        .token;
    assert_eq!(binaries(&fixture, &reader, "").await, (vec![], None));
    let status = get(&fixture, &reader, "/api/v1/admin/status").await.json();
    assert!(
        status.get("uploaded_programs_switched_off").is_none(),
        "{status}"
    );
    give(&fixture, "sales", "status-reader", "viewer").await;
    assert_eq!(binaries(&fixture, &reader, "").await.0, ["sales"]);
    let status = get(&fixture, &reader, "/api/v1/admin/status").await.json();
    assert_eq!(
        status["uploaded_programs_switched_off"],
        serde_json::json!(["sales"])
    );
    let narrow = ["server.status.read", "space.open:ingest"];
    let narrow = entry_token(&fixture, admin, &narrow).await;
    assert_eq!(binaries(&fixture, &narrow, "").await.0, ["ingest"]);
    let status = get(&fixture, &narrow, "/api/v1/admin/status").await.json();
    assert_eq!(
        status["uploaded_programs_switched_off"],
        serde_json::json!(["ingest"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_and_status_name_the_spaces_that_serve_while_off() {
    use openseat_hub::api::admin::status_with;
    use openseat_hub::api::status_reads::{Probe, Role};
    const PART: &str = "uploaded_programs_switched_off";
    let fixture = fixture().await;
    for name in ["sales", "python"] {
        make_space(&fixture, name).await;
    }
    let check = async |on: bool| {
        let mut config = fixture.app.config.clone();
        config.rust.allow_binary = on;
        let (text, _) = openseat_hub::check::report(&config).await;
        let last = text.lines().last().unwrap().to_owned();
        let note = text.lines().find(|line| line.contains("rust.allow_binary"));
        (note.map(str::to_owned), last)
    };
    let (none, before) = check(false).await;
    assert_eq!(none, None);
    let python = openseat_types::plan::VersionPlan::placeholder();
    versions(&fixture, "python", "admin", vec![(python, None)]).await;
    let of = vec![(plan_with(uploaded()), Some(""))];
    versions(&fixture, "sales", "admin", of).await;
    // The rows say that their environments were built, so their trees are on
    // disk, as `check` looks for them.
    use openseat_store::repo::DeploymentRepo;
    for served in fixture.app.store.list_served_trees().await.unwrap() {
        let layout = openseat_hub::config::layout(&fixture.app.config);
        std::fs::create_dir_all(layout.environment(&served.tree)).unwrap();
    }

    // `check` names it as a note: the count of problems is as it was.
    let (note, after) = check(false).await;
    let note = note.expect("the note");
    assert!(
        note.contains("`sales`") && !note.contains("python`"),
        "{note}"
    );
    assert!(!note.contains("PROBLEM"), "{note}");
    assert_eq!(after, before);
    // Its last line is not compared: on PostgreSQL this configuration is not
    // like that of the running Hub, which is a problem (`rust.binary`).
    assert_eq!(check(true).await.0, None);

    let status = get(&fixture, &fixture.admin, "/api/v1/admin/status").await;
    let status = status.json();
    assert_eq!(status[PART], serde_json::json!(["sales"]), "{status}");
    assert!(status.get("unknown").is_none(), "{status}");
    // A read that does not answer is said to be unknown, not to be nothing.
    let slow = Probe {
        slow: Some(Arc::new(|role, part| {
            (role == Role::Database && part == PART).then_some(Duration::from_secs(3))
        })),
        limit: Duration::from_millis(500),
        ..Probe::of(&fixture.app)
    };
    let status = status_with(&fixture.app, &slow).await;
    assert_eq!(status.unknown, [PART]);
    assert!(status.uploaded_programs_switched_off.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_names_no_space_while_the_switch_is_on() {
    let fixture = fixture_with_switch(true).await;
    make_space(&fixture, "sales").await;
    let of = vec![(plan_with(uploaded()), Some(""))];
    versions(&fixture, "sales", "admin", of).await;
    let status = get(&fixture, &fixture.admin, "/api/v1/admin/status").await;
    let status = status.json();
    assert!(
        status.get("uploaded_programs_switched_off").is_none(),
        "{status}"
    );
    assert_eq!(binaries(&fixture, &fixture.admin, "").await.0, ["sales"]);
}

/// A `tar.gz` of a project that names `dist/hello`, which is a script.
fn names_a_program() -> Vec<u8> {
    let project = "schema_version = 1\n[space]\nname = \"sales\"\ntype = \"rust\"\n\
                   [runtime]\nbinary = \"dist/hello\"\n";
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(gz);
    for (path, text) in [("openseat.toml", project), ("dist/hello", "#!/bin/sh\n")] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// The program is a script, so a deployment that is let through ends with
/// `binary.not_elf`: the account was asked again before the file was read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_is_taken_by_the_right_of_the_token_and_of_the_account() {
    use openseat_store::repo::{DeploymentRepo, EventRepo, SpaceRepo, UserRepo};
    let fixture = fixture_with_switch(true).await;
    let owner = account(&fixture, "pub-owner", "publisher").await;
    let manager = account(&fixture, "mgr", "publisher").await;
    let made = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &owner,
        rust_space("sales"),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    give(&fixture, "sales", "mgr", "collaborator").await;
    let path = "/api/v1/spaces/sales/bundles";
    let sent = send(&fixture, "POST", path, Some(&owner), &[], names_a_program()).await;
    assert_eq!(sent.status, StatusCode::CREATED, "{:?}", sent.json());
    let bundle = sent.json()["id"].as_str().unwrap().to_owned();
    let deploy = async |token: &str| {
        json(
            &fixture,
            "POST",
            "/api/v1/spaces/sales/deployments",
            token,
            serde_json::json!({"bundle_id": bundle}),
        )
        .await
    };
    let let_through = async |token: &str| {
        let answer = deploy(token).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.json());
        let id: DeploymentId = answer.json()["id"].as_str().unwrap().parse().unwrap();
        for _ in 0..600 {
            let row = fixture.app.store.deployment(id).await.unwrap().unwrap();
            if row.finished_at.is_some() {
                let code = row.error_code.map(|code| code.as_str());
                assert_eq!(code, Some("binary.not_elf"));
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the deployment does not end");
    };
    let refused = async |token: &str, whose: &str| {
        let answer = deploy(token).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{:?}", answer.json());
        assert_eq!(answer.error.as_deref(), Some("binary.not_allowed"));
        let said = answer.json()["message"].as_str().unwrap().to_owned();
        assert!(
            said.contains(whose) && said.contains("`space.deploy_binary`"),
            "{said}"
        );
    };

    // The token's own reach, though its account is the owner.
    let deploys = entry_token(&fixture, &owner, &["space.deploy:sales"]).await;
    refused(&deploys, "the token of this request").await;
    let both = ["space.deploy:sales", "space.deploy_binary:sales"];
    let_through(&entry_token(&fixture, &owner, &both).await).await;
    let_through(&owner).await;
    // The account's roles in the space as they are now.
    refused(&manager, "the account that asks for it").await;
    let role = ["space.open", "space.deploy", "space.deploy_binary"];
    let role = custom_role(&fixture, "space", "binary-deployer", &role).await;
    give(&fixture, "sales", "mgr", &role).await;
    let_through(&manager).await;

    // The refusal names who asked, and from where.
    let store = &fixture.app.store;
    let space = store.space_by_name("sales").await.unwrap().unwrap().id;
    let manager = store.user_by_name("mgr").await.unwrap().unwrap().id;
    let mut found = None;
    for _ in 0..100 {
        let events = store.list_events(Some(space), None, 100).await.unwrap();
        found = events
            .into_iter()
            .find(|e| e.kind == "binary.refused" && e.actor_id == Some(manager));
        if found.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let event = found.expect("the event of the refusal");
    assert_eq!(event.source_addr, Some([127, 0, 0, 1].into()));
}

/// The other ways a request puts a stored program into service again: the
/// token must cover it there too, though its account is the administrator.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_without_the_right_neither_goes_back_to_a_program_nor_rebuilds_it() {
    use openseat_store::repo::{BackendRepo, RebuildRepo, SpaceRepo};
    use openseat_types::plan::VersionPlan;
    let fixture = fixture_with_switch(true).await;
    let admin = fixture.admin.as_str();
    for name in ["sales", "ingest"] {
        make_space(&fixture, name).await;
    }
    let program = || {
        let VersionPlan::Service(mut plan) = plan_with(uploaded()) else {
            panic!("a service")
        };
        plan.launch.command = vec!["{env}/bin/hello".to_owned()];
        plan.defaults.capacity.slots_per_instance = Some(10);
        (VersionPlan::Service(plan), Some(""))
    };
    let python = (VersionPlan::placeholder(), None);
    versions(&fixture, "sales", "admin", vec![program(), python]).await;
    versions(&fixture, "ingest", "admin", vec![program()]).await;
    for name in ["sales", "ingest"] {
        let store = &fixture.app.store;
        let id = store.space_by_name(name).await.unwrap().unwrap().id;
        store.record_space_backend(id, "testing").await.unwrap();
    }
    let store = &fixture.app.store;
    let lacks = "the token of this request does not cover `space.deploy_binary`";

    // A rollback.
    let back = async |entries: &[&str]| {
        let token = entry_token(&fixture, admin, entries).await;
        let path = "/api/v1/spaces/sales/versions/1/activate";
        json(&fixture, "POST", path, &token, serde_json::json!({})).await
    };
    let refused = back(&["space.deploy:sales", "space.deploy_binary:ingest"]).await;
    assert_eq!(
        refused.status,
        StatusCode::FORBIDDEN,
        "{:?}",
        refused.json()
    );
    assert_eq!(refused.error.as_deref(), Some("binary.not_allowed"));
    let said = refused.json()["message"].as_str().unwrap().to_owned();
    assert!(said.contains(lacks), "{said}");
    let taken = back(&["space.deploy:sales", "space.deploy_binary:sales"]).await;
    assert_eq!(taken.status, StatusCode::ACCEPTED, "{:?}", taken.json());

    // A rebuild: the space is skipped, and the answer says why.
    let rebuild = async |more: &[&str]| {
        let mut entries = vec![
            "server.rebuilds.manage",
            "space.open:ingest",
            "space.deploy:ingest",
        ];
        entries.extend(more);
        let token = entry_token(&fixture, admin, &entries).await;
        let body = serde_json::json!({"spaces": ["ingest"]});
        let answer = json(&fixture, "POST", "/api/v1/admin/rebuilds", &token, body).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.json());
        answer.json()["spaces"][0].clone()
    };
    let skipped = rebuild(&["space.deploy_binary:sales"]).await;
    assert_eq!(skipped["state"], "skipped", "{skipped}");
    let said = skipped["reason"].as_str().unwrap();
    assert!(said.contains(lacks), "{said}");
    // The task that drives rebuilds ends this one after the answer, and only
    // one runs at a time.
    let mut running = true;
    for _ in 0..600 {
        running = store.running_rebuild().await.unwrap().is_some();
        if !running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !running,
        "the rebuild that skipped its only space did not end"
    );
    let taken = rebuild(&["space.deploy_binary:ingest"]).await;
    assert_ne!(taken["state"], "skipped", "{taken}");
}

/// EL-14: the list of secrets says which variable the Hub's own value gives,
/// by name; the value itself is in no answer of the API.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_of_secrets_says_what_the_hub_provides_and_no_answer_has_its_value() {
    use openseat_store::model::SecretChange;
    use openseat_store::repo::{AccessRepo, SpaceRepo};
    const NAME: &str = "SECRET_KEY_BASE";
    let fixture = fixture().await;
    for name in ["hello", "python"] {
        make_space(&fixture, name).await;
    }
    let list = async |space: &str, query: &str| {
        let path = format!("/api/v1/spaces/{space}/secrets{query}");
        let answer = get(&fixture, &fixture.admin, &path).await;
        assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.json());
        answer.json()
    };
    let nothing = serde_json::json!({"items": [], "next": null});
    // Before the first version nothing asks for one.
    assert_eq!(list("hello", "").await, nothing);
    let elixir = plan_with(serde_json::json!({"kind": "elixir_mix", "lockfile": "mix.lock"}));
    let python = openseat_types::plan::VersionPlan::placeholder();
    versions(&fixture, "hello", "admin", vec![(elixir.clone(), None)]).await;
    versions(&fixture, "python", "admin", vec![(python, None)]).await;
    // The answer of any other space is what it was.
    assert_eq!(list("python", "").await, nothing);
    assert_eq!(
        list("hello", "").await,
        serde_json::json!({"items": [], "next": null, "provided_by_hub": [NAME]})
    );

    let store = &fixture.app.store;
    let space = store.space_by_name("hello").await.unwrap().unwrap();
    let none = std::collections::BTreeMap::new();
    let made = fixture
        .app
        .deployer
        .generated_env(&space, elixir.environment().unwrap(), &[&none])
        .await
        .unwrap();
    let value = made[NAME].as_str();
    for route in ROUTES.iter().filter(|r| r.method == Method::Get) {
        let path = route.path.replace("{name}", "hello");
        let answer = get(&fixture, &fixture.admin, &concrete(&path)).await;
        let said = String::from_utf8_lossy(&answer.body);
        assert!(!said.contains(value), "{} says the value", route.path);
    }

    // On every page, also where a secret of another name is; not while a
    // secret of the name is there, whichever page it is on, nor a variable.
    let secret = async |name: &str, there: bool| {
        let name = name.to_owned();
        let change = if there {
            SecretChange::Set {
                name,
                key_id: "1".into(),
                ciphertext: vec![1],
            }
        } else {
            SecretChange::Delete { name }
        };
        store.change_secret(space.id, &change, 1).await.unwrap();
    };
    secret("A", true).await;
    secret("B", true).await;
    for page in ["?limit=1", "?limit=1&after=A"] {
        assert_eq!(list("hello", page).await["provided_by_hub"][0], NAME);
    }
    secret(NAME, true).await;
    for page in ["?limit=1", ""] {
        assert!(list("hello", page).await.get("provided_by_hub").is_none());
    }
    secret(NAME, false).await;
    let mut row = store.space(space.id).await.unwrap().unwrap();
    row.settings.launch.env.insert(NAME.into(), "plain".into());
    store.update_space(&row).await.unwrap();
    assert!(list("hello", "").await.get("provided_by_hub").is_none());
    let mut row = store.space(space.id).await.unwrap().unwrap();
    row.settings.launch.env.clear();
    store.update_space(&row).await.unwrap();
    assert_eq!(list("hello", "").await["provided_by_hub"][0], NAME);
}
