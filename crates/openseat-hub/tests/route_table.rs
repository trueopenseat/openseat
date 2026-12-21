//! The route table (design `roles.md`, §6): every route of the API is
//! checked by its row before its handler runs, so a caller who lacks what a
//! route needs is refused before the body is read, and a caller made for a
//! review is checked as its route is.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_hub::api::{self, Caller, Ctx, ErrorMark};
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use std::net::IpAddr;
use std::sync::Arc;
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

/// An account made by the administrator, and its token.
async fn account(fixture: &Fixture, name: &str, role: &str) -> String {
    let made = json(
        fixture,
        "POST",
        "/api/v1/users",
        &fixture.admin,
        serde_json::json!({"name": name, "role": role}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    token_for(&fixture.app, name, &otp, false).await
}

fn ctx() -> Ctx {
    Ctx {
        request_id: "test-request".to_owned(),
        client: [127, 0, 0, 1].into(),
        https: false,
    }
}

async fn malformed(fixture: &Fixture, method: &str, path: &str, token: &str) -> Answer {
    send(
        fixture,
        method,
        path,
        Some(token),
        &[("content-type", "application/json")],
        "{",
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_or_account_row_refuses_before_the_body_is_read() {
    let fixture = fixture().await;
    let olga = account(&fixture, "olga", "publisher").await;
    let viola = account(&fixture, "viola", "viewer").await;
    // An account's row, the server's row of the users: a caller who lacks
    // the permission is refused, and one who has it meets the body.
    let refused = malformed(&fixture, "POST", "/api/v1/users", &olga).await;
    assert_eq!(
        (refused.status, refused.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("auth.forbidden"))
    );
    let met = malformed(&fixture, "POST", "/api/v1/users", &fixture.admin).await;
    assert_eq!(met.status, StatusCode::BAD_REQUEST);
    // Creating a space needs the server role `publisher`.
    let refused = malformed(&fixture, "POST", "/api/v1/spaces", &viola).await;
    assert_eq!(
        (refused.status, refused.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("auth.forbidden"))
    );
    let met = malformed(&fixture, "POST", "/api/v1/spaces", &olga).await;
    assert_eq!(met.status, StatusCode::BAD_REQUEST);
    // A token that only starts runs may not make tokens.
    let made = json(
        &fixture,
        "POST",
        "/api/v1/tokens",
        &olga,
        serde_json::json!({"label": "runs", "scopes": ["run"]}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let runs = made.json()["value"].as_str().unwrap().to_owned();
    let refused = malformed(&fixture, "POST", "/api/v1/tokens", &runs).await;
    assert_eq!(
        (refused.status, refused.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("auth.forbidden"))
    );
    let met = malformed(&fixture, "POST", "/api/v1/tokens", &olga).await;
    assert_eq!(met.status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_made_for_a_review_is_checked_as_its_route_is() {
    use openseat_types::api::{integrations, tokens};
    let fixture = fixture().await;
    let olga = account(&fixture, "olga", "publisher").await;
    // The person's own session: no scopes.
    let session = |token: String| {
        let app = Arc::clone(&fixture.app);
        async move {
            let mut p = app
                .auth
                .authenticate_bearer(&token, Some([127, 0, 0, 1].into()))
                .await
                .unwrap();
            p.scopes = None;
            p
        }
    };
    let olga_session = session(olga).await;
    let admin_session = session(fixture.admin.clone()).await;
    let refused = Caller::of_person(olga_session.clone(), ctx(), &integrations::CREATE);
    let Err(error) = refused else {
        panic!("a publisher was let make an integration")
    };
    assert_eq!(error.0.code.as_str(), "auth.forbidden");
    assert!(Caller::of_person(admin_session, ctx(), &integrations::CREATE).is_ok());
    assert!(Caller::of_person(olga_session, ctx(), &tokens::LIST).is_ok());
}
