//! The route table (design `roles.md`, §6): every route of the API is
//! checked by its row before its handler runs, so a caller who lacks what a
//! route needs is refused before the body is read, and a caller made for a
//! review is checked as its route is.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_hub::api::{self, Ctx, ErrorMark};
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_store::model::SpaceRole;
use openseat_store::repo::{GalaxyRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::api::{
    Method, Route, access, addresses, admin, backends, bundles, caches, changes, content_types,
    deployments, foreign_bundles, galaxies, groups, hooks, hub_socket, identities, images,
    instances, integrations, interpreters, logs, mail, nodes, params, rebuilds, roles, runs,
    schedules, secrets, sources, spaces, tokens, users, variants, versions,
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
    // The space that a galaxy offers: `sales` has a deployment under way,
    // and does not move.
    let offered = [galaxies::ACCEPT, galaxies::DECLINE];
    let name = if offered.iter().any(|r| r.path == template) {
        "loaned"
    } else {
        "sales"
    };
    template
        .replace("{kind}", "space")
        .replace("{name}", name)
        .replace("{id}", &id)
        .replace("{number}", "1")
        .replace("{secret}", "A_NAME")
        .replace("{value}", "an-alias")
        .replace("{integration}", "nothing-here")
        .replace("{galaxy}", "analytics")
        .replace("{space}", "loaned")
        .replace("{volume}", "shared")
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
/// A body that parses, so that a row checked in its handler, not before
/// it, is reached: attaching needs the state it attaches as, approving the
/// state it approves, and so on.
fn body_for(route: &Route) -> Body {
    let path = route.path;
    let text = match (route.method, path) {
        (Method::Get, _) => return Body::empty(),
        (Method::Put, p) if p.ends_with("/integrations/{integration}") => r#"{"as":"service"}"#,
        (Method::Put, p) if p.ends_with("/source") => {
            r#"{"integration":"a-forge","repository":"a/b","ref":"main"}"#
        }
        (_, p) if p.ends_with("/owner-approval") => r#"{"state":"a state"}"#,
        (Method::Post, p) if p.ends_with("/spaces") => r#"{"name":"fresh-space"}"#,
        (Method::Put, p) if p.ends_with("/offer") => r#"{"to_user":"olga"}"#,
        (Method::Put, p) if p.ends_with("/secrets/{secret}") => r#"{"value":"a value"}"#,
        (Method::Put, p) if p.ends_with("/schedule") => r#"{"schedule":"0 3 * * *"}"#,
        (Method::Put, p) if p.ends_with("/access") => r#"{"visibility":"private","rules":[]}"#,
        (Method::Post, p) if p.ends_with("/addresses") => r#"{"value":"app.example.test"}"#,
        (Method::Put, p) if p.ends_with("/notify") => r#"{"url":"https://hooks.example.test/in"}"#,
        (Method::Put, p) if p.contains("/members/") => r#"{"role":"member"}"#,
        (Method::Post, p) if p.ends_with("/volumes") => {
            r#"{"name":"shared","kind":"process","quota":4096}"#
        }
        (Method::Put, p) if p.contains("/mounts/") => r#"{"path":"/mnt/shared","read_only":true}"#,
        (Method::Put, "/api/v1/users/me/mail") => r#"{"off":true}"#,
        (Method::Post, "/api/v1/admin/mail/test") => r#"{"to":"someone@example.test"}"#,
        _ => "{}",
    };
    Body::from(text)
}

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
        let body = body_for(route);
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
    /// Olga's own token, with no narrower scope.
    olga: String,
    olga_other: String,
    /// Olga's token with the scope `run:sales`: it runs in `sales` and
    /// deploys nothing there.
    olga_runs: String,
    /// A publisher's session who is a viewer of `sales`, and one who is a
    /// collaborator there: their scopes pass, their roles in the space
    /// are what is asked.
    viewer: String,
    collaborator: String,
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

/// A rule of the space `sales` for a user.
async fn grant(fixture: &Fixture, user: &str, role: SpaceRole) {
    use openseat_store::model::{AccessRule, Principal};
    use openseat_store::repo::{AccessRepo, SpaceRepo, UserRepo};
    let store = &fixture.app.store;
    let space = store.space_by_name("sales").await.unwrap().unwrap();
    let user = store.user_by_name(user).await.unwrap().unwrap();
    store
        .put_access_rule(&AccessRule {
            created_at: 0,
            space_id: space.id,
            principal: Principal::User(user.id),
            role,
            galaxy_bound: false,
        })
        .await
        .unwrap();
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
    let olga_runs = token_with(&fixture, &olga, &["run:sales"]).await;
    let viewer = account(&fixture, "vera", "publisher").await;
    let collaborator = account(&fixture, "colin", "publisher").await;
    grant(&fixture, "vera", SpaceRole::Viewer).await;
    grant(&fixture, "colin", SpaceRole::Collaborator).await;
    let ids = written(&fixture).await;
    Narrow {
        ids,
        fixture,
        admin_read,
        olga,
        olga_other,
        olga_runs,
        viewer,
        collaborator,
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
    admin::BINARIES,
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

/// The routes of the roles API that need a server permission (Task H3).
const ROLES_SERVER_ROUTES: &[Route] = &[roles::CREATE, roles::UPDATE, roles::DELETE];

/// The routes of the roles API that need an account permission.
const ROLES_ACCOUNT_ROUTES: &[Route] = &[roles::PERMISSIONS, roles::LIST, roles::GET];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_row_of_the_roles_api_refuses_a_credential_without_its_need() {
    let n = narrow().await;
    let before = snapshot(&n.fixture).await;
    all_refuse(&n, &n.admin_read, ROLES_SERVER_ROUTES).await;
    all_refuse(&n, &n.olga_other, ROLES_ACCOUNT_ROUTES).await;
    assert_eq!(snapshot(&n.fixture).await, before);
}

/// The routes of the account's group (Task D5) that need a server
/// permission.
const ACCOUNT_SERVER_ROUTES: &[Route] = &[
    integrations::CREATE,
    integrations::DISCOVER,
    integrations::UPDATE,
    integrations::DELETE,
    integrations::DISCONNECT_USER,
];

/// The routes of the account's group that need an account permission, a
/// permission in the space `sales`, or the owner of it.
const ACCOUNT_PERSON_ROUTES: &[Route] = &[
    tokens::LIST,
    tokens::GET,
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

/// The routes of a space's deployments, runs, logs and settings (Tasks D6
/// and D7) that a
/// credential with the scope `read` may use, to read.
const SPACE_READ_ROUTES: &[Route] = &[
    spaces::LIST,
    spaces::GET,
    params::GET,
    schedules::GET,
    secrets::LIST,
    access::GET,
    addresses::LIST,
    hooks::NOTIFY_GET,
    mail::GET,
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
    caches::CLEAR,
    runs::CREATE,
    runs::CANCEL,
    spaces::CREATE,
    spaces::UPDATE,
    spaces::DELETE,
    schedules::PUT,
    schedules::DELETE,
    schedules::PAUSE,
    schedules::RESUME,
    secrets::PUT,
    secrets::BATCH,
    secrets::DELETE,
    access::PUT,
    addresses::ADD,
    addresses::REMOVE,
    addresses::SET_PRIMARY,
    hooks::NOTIFY_PUT,
    hooks::NOTIFY_ROTATE,
    hooks::NOTIFY_TEST,
    hooks::NOTIFY_DELETE,
    mail::PUT,
    mail::ME,
    mail::TEST,
];

/// The events of the Hub are the server's.
const HUB_ROUTES: &[Route] = &[logs::HUB_EVENTS];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_row_of_a_spaces_deployments_runs_and_logs_refuses_a_credential_without_its_need() {
    let n = narrow().await;
    let before = snapshot(&n.fixture).await;
    // A token that gives nothing in `sales` reads nothing and changes
    // nothing there; the events of the Hub are the server's.
    all_refuse(&n, &n.olga_other, SPACE_READ_ROUTES).await;
    all_refuse(&n, &n.olga_other, SPACE_WRITE_ROUTES).await;
    all_refuse(&n, &n.olga_other, HUB_ROUTES).await;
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

/// The routes of galaxies that need a server permission.
const GALAXIES_SERVER_ROUTES: &[Route] = &[
    galaxies::CREATE,
    galaxies::PUT_BOUNDS,
    galaxies::RESTORE_VOLUME,
];

/// The lists that show what the caller may open, or is offered.
const GALAXIES_ACCOUNT_ROUTES: &[Route] = &[galaxies::LIST, galaxies::OFFERS];

/// The routes that read one galaxy, and those that change it.
const GALAXY_READ_ROUTES: &[Route] = &[
    galaxies::GET,
    galaxies::MEMBERS,
    galaxies::EVENTS,
    galaxies::SPACES,
    galaxies::SPACE_OFFERS,
    galaxies::VOLUMES,
    galaxies::VOLUME,
];
const GALAXY_WRITE_ROUTES: &[Route] = &[
    galaxies::UPDATE,
    galaxies::DELETE,
    galaxies::PUT_MEMBER,
    galaxies::DELETE_MEMBER,
    galaxies::CREATE_SPACE,
    galaxies::ADOPT,
    galaxies::CREATE_VOLUME,
    galaxies::UPDATE_VOLUME,
    galaxies::DELETE_VOLUME,
];

/// The routes of a space that is in the galaxy, and those of the account
/// that it is offered to.
const GALAXY_SPACE_ROUTES: &[Route] = &[
    galaxies::PUT_OFFER,
    galaxies::DELETE_OFFER,
    galaxies::PUT_MOUNT,
    galaxies::DELETE_MOUNT,
];
const OFFERED_ROUTES: &[Route] = &[galaxies::ACCEPT, galaxies::DECLINE];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_row_of_the_galaxies_refuses_a_credential_without_its_need() {
    use openseat_store::repo::SpaceRepo;
    let n = narrow().await;
    let app = &n.fixture.app;
    let auth = &app.auth;
    let adm = auth
        .authenticate_bearer(&n.fixture.admin, None)
        .await
        .unwrap();
    let olga = app.store.user_by_name("olga").await.unwrap().unwrap();
    let new = openseat_auth::galaxies::NewGalaxy {
        name: "analytics".parse().unwrap(),
        title: None,
        description: None,
        owner: Some(olga.id),
    };
    let made = auth.create_galaxy(&adm, new).await.unwrap();
    let answer = send(
        &n.fixture,
        "POST",
        "/api/v1/spaces",
        Some(&n.olga),
        &[("content-type", "application/json")],
        Body::from(r#"{"name":"loaned"}"#),
    )
    .await;
    assert_eq!(answer.status, StatusCode::CREATED, "{:?}", answer.error);
    let loaned = app.store.space_by_name("loaned").await.unwrap().unwrap();
    all_refuse(&n, &n.admin_read, GALAXIES_SERVER_ROUTES).await;
    all_refuse(&n, &n.olga_other, GALAXIES_ACCOUNT_ROUTES).await;
    // The account owns the galaxy; its token gives nothing there.
    all_refuse(&n, &n.olga_other, GALAXY_READ_ROUTES).await;
    all_refuse(&n, &n.olga_other, GALAXY_WRITE_ROUTES).await;
    all_refuse(&n, &n.admin_read, GALAXY_WRITE_ROUTES).await;
    let left = app.store.galaxy_by_name("analytics").await.unwrap();
    assert_eq!(left.unwrap(), made);

    // `loaned` goes into the galaxy, and is offered to olga.
    let to = openseat_store::model::MoveTo::Galaxy(made.id);
    let loaned = app
        .deployer
        .move_space(loaned.id, loaned.revision, to, olga.id, None)
        .await
        .unwrap();
    app.space_changed(&loaned);
    let offer = auth.offer_space(&adm, &loaned, &olga).await.unwrap();
    all_refuse(&n, &n.olga_other, GALAXY_SPACE_ROUTES).await;
    all_refuse(&n, &n.admin_read, GALAXY_SPACE_ROUTES).await;
    all_refuse(&n, &n.olga_other, OFFERED_ROUTES).await;
    let left = app.store.space(loaned.id).await.unwrap().unwrap();
    assert_eq!(left, loaned);
    let left = app.store.offer(loaned.id).await.unwrap();
    assert_eq!(left.unwrap(), offer);
}

#[test]
fn every_space_row_is_in_one_refusal_test() {
    use openseat_hub::api::route_table::{Need, table};
    let groups: [&[Route]; 15] = [
        SERVER_ROUTES,
        SERVER_ACCOUNT_ROUTES,
        ACCOUNT_SERVER_ROUTES,
        ACCOUNT_PERSON_ROUTES,
        SPACE_READ_ROUTES,
        SPACE_WRITE_ROUTES,
        HUB_ROUTES,
        ROLES_SERVER_ROUTES,
        ROLES_ACCOUNT_ROUTES,
        GALAXIES_SERVER_ROUTES,
        GALAXIES_ACCOUNT_ROUTES,
        GALAXY_READ_ROUTES,
        GALAXY_WRITE_ROUTES,
        GALAXY_SPACE_ROUTES,
        OFFERED_ROUTES,
    ];
    let listed: Vec<&Route> = groups.iter().flat_map(|g| g.iter()).collect();
    for (at, route) in listed.iter().enumerate() {
        assert!(
            !listed[at + 1..].contains(route),
            "{} {} is in two lists",
            route.method,
            route.path
        );
    }
    let mut missing = Vec::new();
    for row in table() {
        let needs_a_test = !row.cases.is_empty()
            || matches!(
                row.need,
                Need::Server(_)
                    | Need::Account(_)
                    | Need::Space(_)
                    | Need::Galaxy(_)
                    | Need::GalaxySpace(..)
                    | Need::Offered
                    | Need::OwnerPerson { .. }
                    | Need::OwnerOrServer { .. }
            );
        if needs_a_test && !listed.contains(&&row.route) {
            missing.push(format!("{} {}", row.route.method, row.route.path));
        }
    }
    assert!(
        missing.is_empty(),
        "rows no refusal test covers: {missing:#?}"
    );
    for route in &listed {
        assert!(
            table().iter().any(|r| r.route == **route),
            "{} {} has no row",
            route.method,
            route.path
        );
    }
}

/// What a viewer of `sales` may not do there, with a session whose scopes
/// pass: the routes that need a collaborator.
const NEEDS_A_COLLABORATOR: &[Route] = &[
    bundles::UPLOAD,
    deployments::CREATE,
    deployments::CANCEL,
    versions::ACTIVATE,
    sources::PUT,
    sources::DELETE,
    instances::RESTART,
    caches::CLEAR,
    runs::CREATE,
    runs::CANCEL,
    schedules::PUT,
    schedules::DELETE,
    secrets::PUT,
    secrets::BATCH,
    secrets::DELETE,
    deployments::LIST,
    secrets::LIST,
];

/// What a collaborator of `sales` may not do there: the owner's routes.
const NEEDS_THE_OWNER: &[Route] = &[
    spaces::DELETE,
    access::GET,
    access::PUT,
    addresses::LIST,
    addresses::ADD,
    addresses::REMOVE,
    addresses::SET_PRIMARY,
    mail::PUT,
    hooks::NOTIFY_PUT,
    hooks::NOTIFY_ROTATE,
    hooks::NOTIFY_TEST,
    hooks::NOTIFY_DELETE,
    hub_socket::APPROVE,
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_that_is_too_low_is_refused_where_the_scope_passes() {
    let n = narrow().await;
    let before = snapshot(&n.fixture).await;
    all_refuse(&n, &n.viewer, NEEDS_A_COLLABORATOR).await;
    all_refuse(&n, &n.viewer, NEEDS_THE_OWNER).await;
    all_refuse(&n, &n.collaborator, NEEDS_THE_OWNER).await;
    assert_eq!(snapshot(&n.fixture).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_that_may_run_in_a_space_cancels_a_run_but_not_a_deployments() {
    let n = narrow().await;
    let cancel = |id: &str| format!("/api/v1/runs/{id}/cancel");
    let post = |path: String| {
        let n = &n;
        async move {
            send(
                &n.fixture,
                "POST",
                &path,
                Some(&n.olga_runs),
                &[("content-type", "application/json")],
                Body::from("{}"),
            )
            .await
        }
    };
    let refused = post(cancel(&n.ids.deploy_run)).await;
    assert_eq!(
        (refused.status, refused.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("auth.forbidden")),
        "a deployment's run"
    );
    let allowed = post(cancel(&n.ids.run)).await;
    assert!(
        allowed.status.is_success(),
        "a plain run: {} {:?}",
        allowed.status,
        allowed.json()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_head_request_is_answered_as_the_get_of_its_route() {
    let n = narrow().await;
    let status = |method: &'static str, path: &'static str, token: Option<String>| {
        let n = &n;
        async move {
            send(
                &n.fixture,
                method,
                path,
                token.as_deref(),
                &[],
                Body::empty(),
            )
            .await
            .status
        }
    };
    // A route that needs nothing.
    let get = status("GET", "/api/v1/meta", None).await;
    assert_eq!(get, StatusCode::OK);
    assert_eq!(status("HEAD", "/api/v1/meta", None).await, get);
    // A route of a space, for the callers that see it differently.
    for token in [
        Some(n.fixture.admin.clone()),
        Some(n.viewer.clone()),
        Some(n.olga_other.clone()),
        None,
    ] {
        let get = status("GET", "/api/v1/spaces/sales", token.clone()).await;
        let head = status("HEAD", "/api/v1/spaces/sales", token.clone()).await;
        assert_eq!(head, get, "{token:?}");
        assert_ne!(head, StatusCode::INTERNAL_SERVER_ERROR, "{token:?}");
    }
}

/// A token of the account that made `token`, with these entries.
async fn entry_token(fixture: &Fixture, token: &str, entries: &[&str]) -> String {
    let made = json(
        fixture,
        "POST",
        "/api/v1/tokens",
        token,
        serde_json::json!({"label": "entries", "scopes": entries}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    made.json()["value"].as_str().unwrap().to_owned()
}

/// A token whose stored entries the API would not make for its account:
/// one with `read`, rewritten in the store.
async fn raw_entry_token(fixture: &Fixture, token: &str, entries: &[&str]) -> String {
    let made = json(
        fixture,
        "POST",
        "/api/v1/tokens",
        token,
        serde_json::json!({"label": "entries", "scopes": ["read"]}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let id = made.json()["id"].as_str().unwrap().parse().unwrap();
    openseat_store::testing_roles::write_token_scopes(&fixture.app.store, id, entries)
        .await
        .unwrap();
    made.json()["value"].as_str().unwrap().to_owned()
}

/// The status and the error code of a request with this token.
async fn ask(
    fixture: &Fixture,
    token: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
    if_match: Option<&str>,
) -> Answer {
    let mut headers = vec![("content-type", "application/json")];
    if let Some(revision) = if_match {
        headers.push(("if-match", revision));
    }
    let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    send(fixture, method, path, Some(token), &headers, body).await
}

async fn get(fixture: &Fixture, token: &str, path: &str) -> Answer {
    ask(fixture, token, "GET", path, None, None).await
}

fn refused(answer: &Answer) -> bool {
    (answer.status, answer.error.as_deref()) == (StatusCode::FORBIDDEN, Some("auth.forbidden"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_log_entry_reads_the_log_and_the_space_and_nothing_else() {
    let n = narrow().await;
    let fixture = &n.fixture;
    let olga = n.olga.clone();
    let made = json(
        fixture,
        "POST",
        "/api/v1/spaces",
        &olga,
        serde_json::json!({"name": "other", "visibility": "private"}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let token = entry_token(fixture, &olga, &["space.logs.read:sales"]).await;
    for path in ["/api/v1/spaces/sales/logs", "/api/v1/spaces/sales"] {
        let answer = get(fixture, &token, path).await;
        assert_eq!(answer.status, StatusCode::OK, "{path}: {:?}", answer.error);
    }
    // The list of spaces is an account route (`account.read`): the entry
    // alone does not open it, and with that permission it lists the one.
    let answer = get(fixture, &token, "/api/v1/spaces").await;
    assert!(refused(&answer), "{} {:?}", answer.status, answer.error);
    let with_account =
        entry_token(fixture, &olga, &["account.read", "space.logs.read:sales"]).await;
    let listed = get(fixture, &with_account, "/api/v1/spaces").await.json();
    let names: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|space| space["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["sales"]);
    for path in [
        "/api/v1/spaces/other/logs",
        "/api/v1/users/me",
        "/api/v1/tokens",
    ] {
        let answer = get(fixture, &token, path).await;
        assert!(
            refused(&answer),
            "{path}: {} {:?}",
            answer.status,
            answer.error
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_deploy_entries_deploy_in_their_two_spaces_only() {
    let n = narrow().await;
    let fixture = &n.fixture;
    let olga = n.olga.clone();
    for name in ["other", "third"] {
        let made = json(
            fixture,
            "POST",
            "/api/v1/spaces",
            &olga,
            serde_json::json!({"name": name, "visibility": "private"}),
        )
        .await;
        assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    }
    let token = entry_token(
        fixture,
        &olga,
        &["space.deploy:sales", "space.deploy:other"],
    )
    .await;
    for (space, allowed) in [("sales", true), ("other", true), ("third", false)] {
        let path = format!("/api/v1/spaces/{space}/restart");
        let answer = ask(
            fixture,
            &token,
            "POST",
            &path,
            Some(serde_json::json!({})),
            None,
        )
        .await;
        // An allowed restart goes on to find that nothing is deployed.
        if allowed {
            assert_eq!(
                answer.error.as_deref(),
                Some("space.not_deployed"),
                "{space}: {}",
                answer.status
            );
        } else {
            assert!(
                refused(&answer),
                "{space}: {} {:?}",
                answer.status,
                answer.error
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entry_needs_the_accounts_permission_too() {
    let n = narrow().await;
    let fixture = &n.fixture;
    let vwr = account(fixture, "vwr", "viewer").await;
    let token = raw_entry_token(fixture, &vwr, &["server.users.read"]).await;
    let answer = get(fixture, &token, "/api/v1/users").await;
    assert!(refused(&answer), "{} {:?}", answer.status, answer.error);

    // Colin deploys in `sales` while he is a collaborator there.
    let token = entry_token(fixture, &n.collaborator, &["space.deploy:sales"]).await;
    let restart = async || {
        ask(
            fixture,
            &token,
            "POST",
            &concrete(instances::RESTART.path, &n.ids),
            Some(serde_json::json!({})),
            None,
        )
        .await
    };
    let allowed = restart().await;
    assert!(!refused(&allowed), "{:?}", allowed.json());
    grant(fixture, "colin", SpaceRole::Viewer).await;
    let answer = restart().await;
    assert!(refused(&answer), "{} {:?}", answer.status, answer.error);
    let listed = get(fixture, &n.collaborator, "/api/v1/tokens").await.json();
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["label"] == "entries"),
        "{listed}"
    );
    grant(fixture, "colin", SpaceRole::Collaborator).await;
    let again = restart().await;
    assert!(!refused(&again), "{:?}", again.json());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_acts_need_deploy_in_the_scope() {
    let n = narrow().await;
    let fixture = &n.fixture;
    let olga = n.olga.clone();
    let attachment = "/api/v1/spaces/sales/integrations/nothing-here";
    let acts = [
        ("PUT", attachment, Some(serde_json::json!({"as": "viewer"}))),
        ("DELETE", attachment, None),
        (
            "POST",
            "/api/v1/spaces/sales/owner-approval",
            Some(serde_json::json!({"state": "a state"})),
        ),
    ];
    // What each act answers once the permission is found: the integration
    // does not exist, and an approval asks for a sign-in in person.
    let reached = [
        "integration.not_found",
        "integration.not_found",
        "auth.recent_signin_required",
    ];
    for entry in [
        "deploy:sales",
        "space.deploy:sales",
        "space-role:collaborator:sales",
    ] {
        let token = entry_token(fixture, &olga, &[entry]).await;
        for ((method, path, body), code) in acts.iter().zip(reached) {
            let answer = ask(fixture, &token, method, path, body.clone(), None).await;
            assert_eq!(
                answer.error.as_deref(),
                Some(code),
                "{entry}: {method} {path}: {}",
                answer.status
            );
        }
    }
    let before = snapshot(fixture).await;
    for entry in ["read", "run:sales", "space.logs.read:sales"] {
        let token = entry_token(fixture, &olga, &[entry]).await;
        for (method, path, body) in &acts {
            let answer = ask(fixture, &token, method, path, body.clone(), None).await;
            assert!(
                refused(&answer),
                "{entry}: {method} {path}: {} {:?}",
                answer.status,
                answer.error
            );
        }
    }
    assert_eq!(snapshot(fixture).await, before);
}

/// Each place that calls `holds_in` has a line here but the nodes of
/// `GET /spaces/{name}`, which need a member of a cluster
/// (`space_nodes_access.rs`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrow_read_token_does_not_see_what_other_permissions_show() {
    use openseat_store::conformance::{bundle, runs as made_runs, version};
    use openseat_store::repo::{DeploymentRepo, RunRepo, SpaceRepo, UserRepo};
    let n = narrow().await;
    let fixture = &n.fixture;
    let olga = n.olga.clone();
    let store = &fixture.app.store;
    let space = store.space_by_name("sales").await.unwrap().unwrap();
    let owner = store.user_by_name("olga").await.unwrap().unwrap();
    let files = bundle(&space, &"b".repeat(64));
    store.insert_bundle(&files).await.unwrap();
    let of = version(&files);
    let of = store.insert_version(&of).await.unwrap();
    let mut with_values = made_runs::run(&of, &owner);
    with_values.params = serde_json::json!({"region": "north"}).as_object().cloned();
    with_values.params_given = true;
    store.insert_run(&with_values).await.unwrap();
    let plain = format!("/api/v1/runs/{}", with_values.id);
    let of_deployment = format!("/api/v1/runs/{}", n.ids.deploy_run);

    let narrow = entry_token(fixture, &olga, &["space.runs.read:sales"]).await;
    let answer = get(fixture, &narrow, &plain).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(answer.json()["params"].is_null(), "{:?}", answer.json());
    let answer = get(fixture, &narrow, &of_deployment).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);

    // Nor does the answer of ending a run show them.
    let ends = entry_token(
        fixture,
        &olga,
        &["space.open:sales", "space.runs.start:sales"],
    )
    .await;
    let path = format!("{plain}/cancel");
    let answer = ask(fixture, &ends, "POST", &path, None, None).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.json());
    assert!(answer.json()["params"].is_null(), "{:?}", answer.json());

    let both = entry_token(
        fixture,
        &olga,
        &["space.runs.read:sales", "space.outputs.read:sales"],
    )
    .await;
    let read = entry_token(fixture, &olga, &["read"]).await;
    for token in [&both, &read, &olga] {
        let answer = get(fixture, token, &plain).await;
        assert_eq!(answer.json()["params"]["region"], "north");
        let answer = get(fixture, token, &of_deployment).await;
        assert_eq!(answer.status, StatusCode::OK);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_access_needs_access_manage_in_the_scope() {
    let n = narrow().await;
    let fixture = &n.fixture;
    let olga = n.olga.clone();
    let path = "/api/v1/spaces/sales/access";
    let put = async |token: &str, visibility: &str| {
        let space = get(fixture, &olga, "/api/v1/spaces/sales").await.json();
        let revision = space["revision"].to_string();
        ask(
            fixture,
            token,
            "PUT",
            path,
            Some(serde_json::json!({"visibility": visibility, "rules": []})),
            Some(&revision),
        )
        .await
    };
    let token = entry_token(fixture, &olga, &["space.deploy:sales"]).await;
    let before = get(fixture, &olga, path).await.json();
    let answer = put(&token, "all_users").await;
    assert!(refused(&answer), "{} {:?}", answer.status, answer.error);
    assert_eq!(get(fixture, &olga, path).await.json(), before);
    // The permission alone changes access, and gives nothing the token
    // does not cover: everyone as `viewer` takes more (AC-18).
    let token = entry_token(fixture, &olga, &["space.access.manage:sales"]).await;
    let answer = put(&token, "all_users").await;
    assert_eq!(
        (answer.status, answer.error.as_deref()),
        (StatusCode::FORBIDDEN, Some("role.not_held"))
    );
    assert_eq!(get(fixture, &olga, path).await.json(), before);
    // Sending back what is there gives nothing.
    let revision = get(fixture, &olga, "/api/v1/spaces/sales").await.json()["revision"].to_string();
    let same = serde_json::json!({
        "visibility": before["visibility"], "rules": before["rules"]
    });
    let answer = ask(fixture, &token, "PUT", path, Some(same), Some(&revision)).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.error);
    let token = entry_token(fixture, &olga, &["deploy"]).await;
    let answer = put(&token, "all_users").await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.error);
}

/// No change of a space whose owner this release cannot read is taken: every
/// route that is no `GET` and names a space answers `503` to an
/// administrator, after the check of the permission, so that who may not
/// open the space learns nothing of it (galaxies, DL-4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_change_of_a_space_of_an_unknown_owner_is_taken() {
    use openseat_hub::api::route_table::{Need, table};
    use openseat_store::repo::SpaceRepo;
    use openseat_store::testing_galaxies as newer;
    let n = narrow().await;
    let fixture = &n.fixture;
    let store = &fixture.app.store;
    let stranger = account(fixture, "pub-plain", "publisher").await;
    let space = store.space_by_name("sales").await.unwrap().unwrap();
    newer::add_newer_schema(store).await.unwrap();
    newer::write_owners(store, space.id, None, None)
        .await
        .unwrap();
    fixture.app.auth.cache().invalidate_all();
    let before = store.space(space.id).await.unwrap().unwrap();
    let mut asked = 0;
    for row in table() {
        let route = &row.route;
        let named = ["/spaces/{name}", "/deployments/{id}", "/runs/{id}"]
            .iter()
            .any(|part| route.path.contains(part));
        // An offer is of a galaxy's space: here there is none, for anybody.
        if !named || route.method == Method::Get || row.need == Need::Offered {
            continue;
        }
        asked += 1;
        let mut path = concrete(route.path, &n.ids);
        if route.path.ends_with("/foreign-bundles") {
            path.push_str("?format=zip");
        }
        let revision = before.revision.to_string();
        let mut headers = vec![("content-type", "application/json")];
        if route.if_match {
            headers.push(("if-match", &revision));
        }
        let call = async |token: &str| {
            let method = route.method.as_str();
            send(
                fixture,
                method,
                &path,
                Some(token),
                &headers,
                body_for(route),
            )
            .await
        };
        let answer = call(&fixture.admin).await;
        assert_eq!(
            (answer.status, answer.error.as_deref()),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("node.space_elsewhere")
            ),
            "{} {}: {}",
            route.method,
            route.path,
            String::from_utf8_lossy(&answer.body)
        );
        let answer = call(&stranger).await;
        assert_eq!(
            answer.status,
            StatusCode::NOT_FOUND,
            "{} {} by who may not open the space: {:?}",
            route.method,
            route.path,
            answer.error
        );
    }
    assert!(asked >= 30, "only {asked} routes were asked");
    assert_eq!(store.space(space.id).await.unwrap().unwrap(), before);
    // Who may open the space and not change it is refused as ever.
    let answer = malformed(fixture, "DELETE", "/api/v1/spaces/sales", &n.viewer).await;
    assert!(refused(&answer), "{} {:?}", answer.status, answer.error);
    // It is read.
    let shown = get(fixture, &fixture.admin, "/api/v1/spaces/sales").await;
    assert_eq!(shown.status, StatusCode::OK, "{:?}", shown.error);
}

/// DL-12: a rule bound to a galaxy counts for its members alone, and the
/// access of the space says so: it is no entry of `rules`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_access_list_shows_a_bound_rule_apart() {
    use openseat_store::model::Principal;
    use openseat_store::repo::{SpaceRepo, UserRepo};
    use openseat_store::testing_galaxies as newer;
    let n = narrow().await;
    let fixture = &n.fixture;
    let store = &fixture.app.store;
    let space = store.space_by_name("sales").await.unwrap().unwrap();
    let vera = store.user_by_name("vera").await.unwrap().unwrap();
    let path = "/api/v1/spaces/sales/access";
    let principals = |shown: &serde_json::Value, list: &str| -> Vec<String> {
        let items = shown[list].as_array().cloned().unwrap_or_default();
        items
            .iter()
            .map(|rule| rule["principal"].as_str().unwrap().to_owned())
            .collect()
    };
    let shown = get(fixture, &fixture.admin, path).await.json();
    assert_eq!(principals(&shown, "rules"), ["colin", "vera"]);
    assert!(principals(&shown, "galaxy_bound").is_empty());
    newer::add_newer_schema(store).await.unwrap();
    newer::bind_rule(store, space.id, Principal::User(vera.id))
        .await
        .unwrap();
    let shown = get(fixture, &fixture.admin, path).await.json();
    assert_eq!(principals(&shown, "rules"), ["colin"], "{shown}");
    assert_eq!(principals(&shown, "galaxy_bound"), ["vera"], "{shown}");
    assert_eq!(shown["galaxy_bound"][0]["role"], "viewer", "{shown}");
}
