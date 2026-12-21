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
use openseat_types::api::{
    Method, Route, admin, backends, bundles, changes, content_types, deployments, foreign_bundles,
    groups, hub_socket, identities, images, instances, integrations, interpreters, logs, nodes,
    rebuilds, runs, sources, tokens, users, variants, versions,
};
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

/// A path with something in each variable segment: the space `sales`.
fn concrete(template: &str, ids: &Ids) -> String {
    let id = if template.contains("/deployments/") {
        ids.deployment.clone()
    } else if template.contains("/runs/") {
        ids.run.clone()
    } else if template.contains("/changes/") {
        ids.change.clone()
    } else {
        openseat_types::id::DeploymentId::new().to_string()
    };
    template
        .replace("{name}", "sales")
        .replace("{id}", &id)
        .replace("{number}", "1")
        .replace("{secret}", "A_NAME")
        .replace("{value}", "an-alias")
        .replace("{integration}", "nothing-here")
}

/// A token of the account that made `token`, with these scopes.
async fn token_with(fixture: &Fixture, token: &str, scopes: &[&str]) -> String {
    let made = json(
        fixture,
        "POST",
        "/api/v1/tokens",
        token,
        serde_json::json!({"label": "narrow", "scopes": scopes}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    made.json()["value"].as_str().unwrap().to_owned()
}

/// What a refused request must leave as it was: the accounts, the groups,
/// the integrations and the space `sales` with its attachments.
async fn snapshot(fixture: &Fixture) -> Vec<serde_json::Value> {
    let mut seen = Vec::new();
    for path in [
        "/api/v1/users",
        "/api/v1/groups",
        "/api/v1/integrations",
        "/api/v1/spaces/sales",
        "/api/v1/spaces/sales/integrations",
    ] {
        let answer = send(
            fixture,
            "GET",
            path,
            Some(&fixture.admin),
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{path}");
        seen.push(answer.json());
    }
    seen
}

/// Calls each route once with this token and expects `403`.
async fn all_refuse(n: &Narrow, token: &str, routes: &[Route]) {
    let fixture = &n.fixture;
    for route in routes {
        let mut path = concrete(route.path, &n.ids);
        // The query a route reads before its handler runs.
        if route.path.ends_with("/foreign-bundles") {
            path.push_str("?format=zip");
        }
        let mut headers = vec![("content-type", "application/json")];
        if route.if_match {
            headers.push(("if-match", "1"));
        }
        // A row checked in its handler, not before it, is reached only by a
        // body that parses: attaching needs the state it attaches as, approving the state it approves.
        let body = if route.method == Method::Get {
            Body::empty()
        } else if route.path.ends_with("/integrations/{integration}") && route.method == Method::Put
        {
            Body::from(r#"{"as":"service"}"#)
        } else if route.path.ends_with("/source") && route.method == Method::Put {
            Body::from(r#"{"integration":"a-forge","repository":"a/b","ref":"main"}"#)
        } else if route.path.ends_with("/owner-approval") {
            Body::from(r#"{"state":"a state"}"#)
        } else {
            Body::from("{}")
        };
        let answer = send(
            fixture,
            route.method.as_str(),
            &path,
            Some(token),
            &headers,
            body,
        )
        .await;
        assert_eq!(
            (answer.status, answer.error.as_deref()),
            (StatusCode::FORBIDDEN, Some("auth.forbidden")),
            "{} {}",
            route.method,
            route.path
        );
    }
}

/// The deployment, the run and the change that the space `sales` holds, and
/// a run that belongs to a deployment.
struct Ids {
    deployment: String,
    run: String,
    deploy_run: String,
    change: String,
}

/// The fixture of the refusal tests: the administrator, olga (a publisher)
/// who owns the private space `sales`, and two narrow tokens: the
/// administrator's with the scope `read`, and olga's with `run:other`, which
/// opens `sales` and gives nothing there.
struct Narrow {
    ids: Ids,
    fixture: Fixture,
    admin_read: String,
    olga_other: String,
}

/// A deployment, two runs and a change in `sales`, written to the store.
async fn written(fixture: &Fixture) -> Ids {
    use openseat_store::conformance::{bundle, change, deployment, runs, version};
    use openseat_store::model::ChangeKind;
    use openseat_store::repo::{DeploymentRepo, RunRepo, SpaceRepo, UserRepo};
    use openseat_types::api::runs::RunTrigger;
    let store = &fixture.app.store;
    let space = store.space_by_name("sales").await.unwrap().unwrap();
    let owner = store.user_by_name("olga").await.unwrap().unwrap();
    let bundle = bundle(&space, &"a".repeat(64));
    store.insert_bundle(&bundle).await.unwrap();
    let made = version(&bundle);
    store.insert_version(&made).await.unwrap();
    let deployment = deployment(&bundle, &owner);
    store.lock_space(&deployment).await.unwrap();
    let run = runs::run(&made, &owner);
    store.insert_run(&run).await.unwrap();
    let mut deploy_run = runs::run(&made, &owner);
    deploy_run.trigger = RunTrigger::Deploy;
    store.insert_run(&deploy_run).await.unwrap();
    let change = change(&space, &owner, ChangeKind::Settings);
    store.insert_change(&change).await.unwrap();
    Ids {
        deployment: deployment.id.to_string(),
        run: run.id.to_string(),
        deploy_run: deploy_run.id.to_string(),
        change: change.id.to_string(),
    }
}

async fn narrow() -> Narrow {
    let fixture = fixture().await;
    let olga = account(&fixture, "olga", "publisher").await;
    let made = json(
        &fixture,
        "POST",
        "/api/v1/spaces",
        &olga,
        serde_json::json!({"name": "sales", "visibility": "private"}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let admin_read = token_with(&fixture, &fixture.admin, &["read"]).await;
    let olga_other = token_with(&fixture, &olga, &["run:other"]).await;
    let ids = written(&fixture).await;
    Narrow {
        ids,
        fixture,
        admin_read,
        olga_other,
    }
}

/// The routes of the server's group (Task D4).
const SERVER_ROUTES: &[Route] = &[
    users::CREATE,
    users::LIST,
    users::GET,
    users::UPDATE,
    users::DELETE,
    identities::LIST,
    identities::CREATE,
    identities::DELETE,
    groups::LIST,
    groups::CREATE,
    groups::GET,
    groups::PUT,
    groups::DELETE,
    nodes::LIST,
    nodes::CONFIRMATION,
    nodes::CONFIRM,
    nodes::DRAIN,
    rebuilds::CREATE,
    rebuilds::GET,
    rebuilds::CANCEL,
    backends::LIST,
    backends::SET_STATE,
    images::LIST,
    admin::STATUS,
    content_types::CHECK,
    content_types::RELOAD,
];

/// The routes of the server's group that need an account permission.
const SERVER_ACCOUNT_ROUTES: &[Route] = &[users::ME];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_row_of_the_servers_routes_refuses_a_credential_without_its_need() {
    let n = narrow().await;
    let before = snapshot(&n.fixture).await;
    all_refuse(&n, &n.admin_read, SERVER_ROUTES).await;
    all_refuse(&n, &n.olga_other, SERVER_ACCOUNT_ROUTES).await;
    assert_eq!(snapshot(&n.fixture).await, before);
}

/// The routes of the account's group (Task D5) that need a server
/// permission.
const ACCOUNT_SERVER_ROUTES: &[Route] = &[
    integrations::CREATE,
    integrations::UPDATE,
    integrations::DELETE,
    integrations::DISCONNECT_USER,
];

/// The routes of the account's group that need an account permission, a
/// permission in the space `sales`, or the owner of it.
const ACCOUNT_PERSON_ROUTES: &[Route] = &[
    tokens::LIST,
    tokens::CREATE,
    tokens::DELETE,
    integrations::LIST,
    integrations::GET,
    integrations::MY_CONNECTIONS,
    integrations::DISCONNECT_MINE,
    interpreters::LIST,
    content_types::LIST,
    content_types::DETECT,
    hub_socket::MY_GRANTS,
    hub_socket::WITHDRAW_GRANT,
    hub_socket::LIST_ATTACHMENTS,
    hub_socket::ATTACH,
    hub_socket::DETACH,
    hub_socket::APPROVE,
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_row_of_the_accounts_routes_refuses_a_credential_without_its_need() {
    let n = narrow().await;
    let before = snapshot(&n.fixture).await;
    all_refuse(&n, &n.admin_read, ACCOUNT_SERVER_ROUTES).await;
    all_refuse(&n, &n.olga_other, ACCOUNT_PERSON_ROUTES).await;
    assert_eq!(snapshot(&n.fixture).await, before);
}

/// The routes of a space's deployments, runs and logs (Task D6) that a
/// credential with the scope `read` may use, to read.
const SPACE_READ_ROUTES: &[Route] = &[
    deployments::LIST,
    deployments::GET,
    deployments::LOG,
    versions::LIST,
    changes::GET,
    sources::GET,
    instances::LIST,
    runs::LIST,
    runs::GET,
    runs::LOG,
    runs::OUTPUTS,
    logs::LOGS,
    logs::EVENTS,
    variants::LIST,
];

/// The routes of the same group that change something.
const SPACE_WRITE_ROUTES: &[Route] = &[
    bundles::UPLOAD,
    foreign_bundles::UPLOAD,
    deployments::CREATE,
    deployments::CANCEL,
    versions::ACTIVATE,
    sources::PUT,
    sources::UNFOLLOW,
    sources::DELETE,
    instances::RESTART,
    runs::CREATE,
    runs::CANCEL,
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_row_of_a_spaces_deployments_runs_and_logs_refuses_a_credential_without_its_need() {
    let n = narrow().await;
    let before = snapshot(&n.fixture).await;
    // A token that gives nothing in `sales` reads nothing and changes
    // nothing there; the events of the Hub are the server's.
    all_refuse(&n, &n.olga_other, SPACE_READ_ROUTES).await;
    all_refuse(&n, &n.olga_other, SPACE_WRITE_ROUTES).await;
    all_refuse(&n, &n.olga_other, &[logs::HUB_EVENTS]).await;
    // A token that may only read changes nothing, and ends no run of a
    // deployment.
    all_refuse(&n, &n.admin_read, SPACE_WRITE_ROUTES).await;
    for token in [&n.admin_read, &n.olga_other] {
        let path = format!("/api/v1/runs/{}/cancel", n.ids.deploy_run);
        let answer = send(
            &n.fixture,
            "POST",
            &path,
            Some(token),
            &[("content-type", "application/json")],
            Body::from("{}"),
        )
        .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(snapshot(&n.fixture).await, before);
}
