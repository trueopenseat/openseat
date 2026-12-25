//! The roles design, AC4: every check of the Hub evaluates from the
//! snapshot of the roles (design `roles.md`, sections 3 and 7). Accounts
//! hold server roles through groups, and the generalised fresh sign-in of
//! the dashboard's token is asked of what only such a role gives.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_hub::api::{self, Ctx, ErrorMark};
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_store::model::{Group, RolePerms, RoleRow, SpaceRole};
use openseat_store::repo::{AccessRepo, GroupRepo, RoleRepo, SessionRepo, SpaceRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use openseat_types::id::{GroupId, SessionId, UserId};
use openseat_types::permissions::{Perm, PermSet, RoleKind};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const PASSWORD: &str = "a password of the test";

/// A server role `auditor`: no permission, reach `viewer`, every-space role
/// `viewer`.
const K3: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a63";
/// A server role `status-reader`: `server.status.read`, reach `viewer`.
const K5: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a65";

const MINUTE: i64 = 60_000;

struct Fixture {
    _dir: tempfile::TempDir,
    app: Arc<App>,
    router: axum::Router,
    /// A token of the administrator with every scope.
    admin: String,
}

fn config(dir: &std::path::Path) -> HubConfig {
    let database = openseat_store::testing_postgres::database_table_for(dir);
    // The safeguards are lifted, as the other Hubs of the tests lift them.
    let backends = "[[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n\
                    [safeguards]\nallow_unprotected = true\n";
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [access]\ncache_ttl = \"200ms\"\nmax_stale = \"5s\"\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [limits]\nbundle_size = \"64KiB\"\n\
         [dashboard]\nenabled = true\nhost = \"dash.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n{1}{2}",
        dir.display(),
        backends,
        database,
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

async fn fixture() -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let app = startup::build(config(dir.path()), None).await.unwrap();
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

    /// The status and the error code, for an assertion.
    fn outcome(&self) -> (u16, Option<&str>) {
        (self.status.as_u16(), self.error.as_deref())
    }
}

async fn send(
    fixture: &Fixture,
    method: &str,
    path: &str,
    token: &str,
    body: impl Into<Body>,
) -> Answer {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json");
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

async fn get(fixture: &Fixture, path: &str, token: &str) -> Answer {
    send(fixture, "GET", path, token, Body::empty()).await
}

/// An account made directly, with its token and its id.
async fn account(fixture: &Fixture, name: &str, role: &str) -> (String, UserId) {
    let made = send(
        fixture,
        "POST",
        "/api/v1/users",
        &fixture.admin,
        serde_json::json!({"name": name, "role": role}).to_string(),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = fixture
        .app
        .store
        .user_by_name(name)
        .await
        .unwrap()
        .unwrap()
        .id;
    (token_for(&fixture.app, name, &otp, false).await, id)
}

/// A private space of `owner` named `name`.
async fn make_space(
    fixture: &Fixture,
    owner_token: &str,
    name: &str,
) -> openseat_store::model::Space {
    let made = send(
        fixture,
        "POST",
        "/api/v1/spaces",
        owner_token,
        serde_json::json!({"name": name, "type": "fastapi"}).to_string(),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    fixture
        .app
        .store
        .space_by_name(name)
        .await
        .unwrap()
        .expect("the space")
}

async fn rule(
    fixture: &Fixture,
    space: &openseat_store::model::Space,
    user: UserId,
    role: SpaceRole,
) {
    fixture
        .app
        .store
        .put_access_rule(&openseat_store::model::AccessRule {
            created_at: 0,
            space_id: space.id,
            principal: openseat_store::model::Principal::User(user),
            role,
            galaxy_bound: false,
        })
        .await
        .unwrap();
    fixture.app.auth.cache().invalidate(space.id);
}

/// Adds a server role the plan's tests need, and loads it.
async fn insert_server_role(
    fixture: &Fixture,
    key: &str,
    name: &str,
    perms: PermSet,
    every_space: Option<&str>,
) {
    let row = RoleRow {
        kind: RoleKind::Server,
        key: key.to_owned(),
        name: name.to_owned(),
        description: String::new(),
        permissions: RolePerms::Set(perms),
        reach: Some("viewer".to_owned()),
        every_space: every_space.map(str::to_owned),
        space_role: None,
        locked: false,
        seeded: false,
        revision: 1,
        created_at: 0,
        updated_at: 0,
    };
    let written = fixture.app.store.insert_role(&row).await.unwrap();
    fixture
        .app
        .auth
        .roles_changed(written.access_revision)
        .await
        .unwrap();
}

/// A group of `member` that holds the server role `role`.
async fn group_with_role(fixture: &Fixture, name: &str, member: UserId, role: &str) {
    let store = &fixture.app.store;
    let group = Group {
        id: GroupId::new(),
        created_at: 0,
        updated_at: 0,
        revision: 1,
        name: name.to_owned(),
        source: openseat_store::model::LOCAL_SOURCE.to_owned(),
    };
    store.insert_group(&group).await.unwrap();
    store.add_group_member(group.id, member, 0).await.unwrap();
    let held = store
        .role(RoleKind::Server, role)
        .await
        .unwrap()
        .expect("the role");
    let written = store
        .set_group_server_role(group.id, group.revision, Some((role, held.revision)), 0)
        .await
        .unwrap();
    fixture
        .app
        .auth
        .roles_changed(written.access_revision)
        .await
        .unwrap();
    fixture.app.auth.cache().invalidate_groups();
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// The dashboard's token of `name`, whose session signed in by proof
/// `ago` milliseconds ago.
async fn dashboard_token(fixture: &Fixture, name: &str, ago: i64) -> String {
    use openseat_auth::dashboard::{DashboardAuthorized, challenge_of};
    let store = &fixture.app.store;
    let user = store.user_by_name(name).await.unwrap().unwrap();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let value = format!("{:v>43}", format!("session-{n}"));
    let at = now();
    store
        .insert_session(&openseat_store::model::Session {
            id: SessionId::new(),
            created_at: at,
            updated_at: at,
            revision: 1,
            user_id: user.id,
            value_hash: openseat_secrets::token_hash(&value),
            expires_at: at + 60 * MINUTE,
            last_seen_at: at,
            signed_in_at: Some(at - ago),
            not_after: None,
        })
        .await
        .unwrap();
    let secret = format!("{:s>43}", format!("secret-{n}"));
    let DashboardAuthorized::Code(code) = fixture
        .app
        .auth
        .authorize_dashboard(Some(&value), &challenge_of(&secret))
        .await
        .unwrap()
    else {
        panic!("no code");
    };
    fixture
        .app
        .auth
        .exchange_dashboard_code(&code, &secret)
        .await
        .unwrap()
        .value
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_every_space_role_needs_a_fresh_sign_in_on_the_dashboard() {
    let f = fixture().await;
    let (owner, owner_id) = account(&f, "pub-owner", "publisher").await;
    let (vwr, vwr_id) = account(&f, "vwr", "viewer").await;
    let _ = owner_id;
    let sales = make_space(&f, &owner, "sales").await;
    let shared = make_space(&f, &owner, "shared").await;
    rule(&f, &shared, vwr_id, SpaceRole::Viewer).await;
    // Without the role, a private space is closed to the account.
    assert_eq!(get(&f, "/api/v1/spaces/sales", &vwr).await.outcome().0, 404);

    insert_server_role(&f, K3, "auditor", PermSet::EMPTY, Some("viewer")).await;
    group_with_role(&f, "auditors", vwr_id, K3).await;
    let _ = sales;

    // With a token, the role reaches the private space at once.
    assert_eq!(
        get(&f, "/api/v1/spaces/sales", &vwr).await.outcome(),
        (200, None)
    );
    // Through the dashboard, twenty minutes after the sign-in by proof, it
    // does not: only what the account's own grants give.
    let stale = dashboard_token(&f, "vwr", 20 * MINUTE).await;
    assert_eq!(
        get(&f, "/api/v1/spaces/sales", &stale).await.outcome(),
        (403, Some("auth.fresh_signin_required"))
    );
    assert_eq!(
        get(&f, "/api/v1/spaces/shared", &stale).await.outcome(),
        (200, None)
    );
    // The list shows the shared space and not the other.
    let listed = get(&f, "/api/v1/spaces", &stale).await.json();
    let names: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["shared"]);
    // A minute after the sign-in by proof, it does.
    let fresh = dashboard_token(&f, "vwr", MINUTE).await;
    assert_eq!(
        get(&f, "/api/v1/spaces/sales", &fresh).await.outcome(),
        (200, None)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_read_by_a_custom_role_needs_a_fresh_sign_in_on_the_dashboard() {
    let f = fixture().await;
    let (vwr, vwr_id) = account(&f, "vwr", "viewer").await;
    insert_server_role(
        &f,
        K5,
        "status-reader",
        PermSet::of(&[Perm::ServerStatusRead]),
        None,
    )
    .await;
    group_with_role(&f, "status", vwr_id, K5).await;

    let stale = dashboard_token(&f, "vwr", 20 * MINUTE).await;
    assert_eq!(
        get(&f, "/api/v1/admin/status", &stale).await.outcome(),
        (403, Some("auth.fresh_signin_required"))
    );
    let fresh = dashboard_token(&f, "vwr", MINUTE).await;
    assert_eq!(
        get(&f, "/api/v1/admin/status", &fresh).await.outcome(),
        (200, None)
    );
    // What the role does not give is refused as before, fresh or not.
    assert_eq!(
        get(&f, "/api/v1/users", &vwr).await.outcome(),
        (403, Some("auth.forbidden"))
    );
    assert_eq!(
        get(&f, "/api/v1/users", &stale).await.outcome(),
        (403, Some("auth.forbidden"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reach_bounds_a_rule_and_a_publishers_group_lifts_it() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (vwr, vwr_id) = account(&f, "vwr", "viewer").await;
    let sales = make_space(&f, &owner, "sales").await;
    rule(&f, &sales, vwr_id, SpaceRole::Collaborator).await;

    // The deployments of a space are read by a collaborator, not a viewer.
    let deploys = || async {
        get(&f, "/api/v1/spaces/sales/deployments", &vwr)
            .await
            .status
            .as_u16()
    };
    let logs = || async {
        get(&f, "/api/v1/spaces/sales/logs", &vwr)
            .await
            .status
            .as_u16()
    };
    let role_in_list = || async {
        let listed = get(&f, "/api/v1/spaces", &vwr).await.json();
        listed["items"][0]["my_role"].as_str().map(str::to_owned)
    };
    assert_eq!(deploys().await, 403);
    assert_eq!(logs().await, 403);
    assert_eq!(role_in_list().await.as_deref(), Some("viewer"));

    // A narrow role does not lift the reach.
    insert_server_role(
        &f,
        K5,
        "status-reader",
        PermSet::of(&[Perm::ServerStatusRead]),
        None,
    )
    .await;
    group_with_role(&f, "support", vwr_id, K5).await;
    assert_eq!(deploys().await, 403);
    assert_eq!(logs().await, 403);

    // The publisher's reach does.
    group_with_role(&f, "publishers", vwr_id, "publisher").await;
    assert_eq!(deploys().await, 200);
    assert_ne!(logs().await, 403);
    assert_eq!(role_in_list().await.as_deref(), Some("collaborator"));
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_log_stream_ends_after_its_role_loses_the_permission() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (plain, plain_id) = account(&f, "pub-plain", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    rule(&f, &sales, plain_id, SpaceRole::Collaborator).await;

    let path = "/api/v1/spaces/sales/logs?follow=true";
    let open = |token: String| {
        let router = f.router.clone();
        async move {
            let request = Request::builder()
                .method("GET")
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            router.oneshot(request).await.unwrap()
        }
    };
    let followed = open(plain.clone()).await;
    assert_eq!(followed.status(), StatusCode::OK);
    let kept = open(owner.clone()).await;
    assert_eq!(kept.status(), StatusCode::OK);

    // The collaborator role loses `space.logs.read`.
    let mut role = f
        .app
        .store
        .role(RoleKind::Space, "collaborator")
        .await
        .unwrap()
        .unwrap();
    let RolePerms::Set(set) = role.permissions else {
        panic!("a set");
    };
    role.permissions = RolePerms::Set(set.without(Perm::SpaceLogsRead));
    let written = f.app.store.update_role(&role).await.unwrap();
    f.app
        .auth
        .roles_changed(written.access_revision)
        .await
        .unwrap();

    assert!(
        ends(followed, Duration::from_secs(5)).await,
        "the stream goes on after its role lost the permission"
    );
    // The owner's stream is not touched by it.
    assert!(!ends(kept, Duration::from_secs(1)).await);
    assert_eq!(open(plain).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn users_me_lists_the_accounts_permissions() {
    let f = fixture().await;
    let (_plain, _) = account(&f, "pub-plain", "publisher").await;
    let (vwr, vwr_id) = account(&f, "vwr", "viewer").await;
    let names = |me: serde_json::Value| -> Vec<String> {
        me["permissions"]
            .as_array()
            .map(|all| all.iter().map(|p| p.as_str().unwrap().to_owned()).collect())
            .unwrap_or_default()
    };
    let me = |token: String| {
        let f = &f;
        async move { names(get(f, "/api/v1/users/me", &token).await.json()) }
    };
    let account_perms = ["account.edit", "account.read", "account.tokens"];

    // The administrator holds every server and account permission.
    let held = me(f.admin.clone()).await;
    let mut every: Vec<String> = PermSet::kind(openseat_types::permissions::Kind::Server)
        .names()
        .into_iter()
        .chain(account_perms)
        .map(str::to_owned)
        .collect();
    every.sort();
    assert_eq!(held, every);

    // A viewer holds the three account permissions; in the group
    // `publishers` it holds what a publisher holds.
    assert_eq!(me(vwr.clone()).await, account_perms);
    group_with_role(&f, "publishers", vwr_id, "publisher").await;
    let held = me(vwr).await;
    let mut want: Vec<String> = account_perms.iter().map(|p| (*p).to_owned()).collect();
    want.push("server.spaces.create".to_owned());
    want.sort();
    assert_eq!(held, want);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_goes_on_for_a_holder_of_the_permission_by_a_group() {
    let f = fixture().await;
    let (_, plain_id) = account(&f, "pub-plain", "publisher").await;
    let holds = || async {
        f.app
            .auth
            .user_holds_server_permission(plain_id, Perm::ServerRebuildsManage)
            .await
            .unwrap()
    };
    assert!(!holds().await);
    insert_server_role(
        &f,
        K5,
        "rebuilder",
        PermSet::of(&[Perm::ServerRebuildsManage]),
        None,
    )
    .await;
    group_with_role(&f, "rebuilders", plain_id, K5).await;
    assert!(holds().await);
    // The Hub gives the deployer the same answer: the account that holds
    // the permission through a group is not skipped as "no longer allowed".
    let mut user = f.app.store.user(plain_id).await.unwrap().unwrap();
    user.disabled = true;
    f.app.store.update_user(&user).await.unwrap();
    assert!(!holds().await, "a disabled account rebuilds nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_roles_are_read_before_the_hub_recovers_anything() {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    // `build` returns an app whose roles are loaded, before `recover` starts
    // the mail, following and rebuilds.
    let app = startup::build(config(dir.path()), None).await.unwrap();
    assert!(app.auth.roles().is_ok());
    assert!(app.auth.role_view().snapshot().is_ok());
    startup::recover(&app).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_is_allowed_when_a_group_lifts_the_reach_that_held_a_rule_down() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (vwr, vwr_id) = account(&f, "vwr", "viewer").await;
    let sales = make_space(&f, &owner, "sales").await;
    rule(&f, &sales, vwr_id, SpaceRole::Collaborator).await;
    // A write of a collaborator, with no body to read first.
    let write = || async {
        send(
            &f,
            "DELETE",
            "/api/v1/spaces/sales/secrets/A_NAME",
            &vwr,
            Body::empty(),
        )
        .await
        .status
        .as_u16()
    };
    assert_eq!(write().await, 403);
    group_with_role(&f, "publishers", vwr_id, "publisher").await;
    // The check lets the write through: the secret is not set, so the
    // answer is the handler's own, not found.
    assert_eq!(write().await, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_asks_for_space_deploy_in_each_space_through_the_hub() {
    use openseat_deploy::rebuild::{NO_ACTIVE_VERSION, NO_DEPLOY_HERE};
    use openseat_types::api::rebuilds::RebuildRequest;
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (_, plain_id) = account(&f, "pub-plain", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    insert_server_role(
        &f,
        K5,
        "rebuilder",
        PermSet::of(&[Perm::ServerRebuildsManage]),
        None,
    )
    .await;
    group_with_role(&f, "rebuilders", plain_id, K5).await;
    let request = || RebuildRequest {
        spaces: vec!["sales".parse().unwrap()],
        ..RebuildRequest::default()
    };
    // Holding the permission through a group is not enough in a space the
    // account cannot open: the space is not named.
    let hidden = f
        .app
        .deployer
        .start_rebuild(plain_id, request(), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap_err();
    assert_eq!(hidden.code, openseat_types::ErrorCode::RequestNotFound);
    // A viewer may open it but not deploy to it: skipped with the reason.
    rule(&f, &sales, plain_id, SpaceRole::Viewer).await;
    let skipped = f
        .app
        .deployer
        .start_rebuild(plain_id, request(), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    assert_eq!(skipped.spaces[0].reason.as_deref(), Some(NO_DEPLOY_HERE));
    // Wait for the rebuild to end before the next.
    for _ in 0..100 {
        let now = f.app.deployer.rebuild(skipped.id).await.unwrap().unwrap();
        if now.state != openseat_types::api::rebuilds::RebuildState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A collaborator passes the check; this space has no active version.
    rule(&f, &sales, plain_id, SpaceRole::Collaborator).await;
    let passed = f
        .app
        .deployer
        .start_rebuild(plain_id, request(), &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    assert_eq!(passed.spaces[0].reason.as_deref(), Some(NO_ACTIVE_VERSION));
}

/// A rebuild names no space its caller cannot open: through the Hub a hidden
/// space answers exactly as one that does not exist, in each refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_through_the_hub_answers_for_a_hidden_space_as_for_a_missing_one() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    make_space(&f, &owner, "secret").await;
    // An account made an administrator for its token, and a publisher after.
    let made = send(
        &f,
        "POST",
        "/api/v1/users",
        &f.admin,
        serde_json::json!({"name": "pub-plain", "role": "admin"}).to_string(),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    let token = token_for(&f.app, "pub-plain", &otp, true).await;
    let mut user = f
        .app
        .store
        .user_by_name("pub-plain")
        .await
        .unwrap()
        .unwrap();
    let plain_id = user.id;
    user.role = openseat_store::model::ServerRole::Publisher;
    f.app.store.update_user(&user).await.unwrap();
    insert_server_role(
        &f,
        K5,
        "rebuilder",
        PermSet::of(&[Perm::ServerRebuildsManage]),
        None,
    )
    .await;
    group_with_role(&f, "rebuilders", plain_id, K5).await;
    for body in [
        |name: &str| serde_json::json!({"spaces": [name], "to_backend": "zzz"}),
        |name: &str| serde_json::json!({"spaces": [name]}),
    ] {
        let hidden = send(
            &f,
            "POST",
            "/api/v1/admin/rebuilds",
            &token,
            body("secret").to_string(),
        )
        .await;
        let missing = send(
            &f,
            "POST",
            "/api/v1/admin/rebuilds",
            &token,
            body("nowhere").to_string(),
        )
        .await;
        // The route lets this caller in, so the answers are the handler's.
        assert_ne!(
            missing.status,
            StatusCode::FORBIDDEN,
            "{:?}",
            missing.json()
        );
        assert_eq!(hidden.status, missing.status, "{:?}", hidden.json());
        assert_eq!(hidden.error, missing.error);
        // The names differ, so the texts are compared with the name taken out.
        let text = |a: &Answer, name: &str| {
            a.json()["message"]
                .as_str()
                .expect("a message")
                .replace(name, "NAME")
        };
        assert_eq!(text(&hidden, "secret"), text(&missing, "nowhere"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_sign_in_is_asked_only_where_the_role_gives_what_the_request_needs() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (_, vwr_id) = account(&f, "vwr", "viewer").await;
    make_space(&f, &owner, "sales").await;
    insert_server_role(&f, K3, "auditor", PermSet::EMPTY, Some("viewer")).await;
    group_with_role(&f, "auditors", vwr_id, K3).await;
    let stale = dashboard_token(&f, "vwr", 20 * MINUTE).await;
    // The role gives the viewer's set in every space: the open is asked to
    // prove itself, but the deployments are not in a viewer's set, so a
    // fresh sign-in would not help and the refusal is the plain one.
    assert_eq!(
        get(&f, "/api/v1/spaces/sales", &stale).await.outcome(),
        (403, Some("auth.fresh_signin_required"))
    );
    assert_eq!(
        get(&f, "/api/v1/spaces/sales/deployments", &stale)
            .await
            .outcome(),
        (403, Some("auth.forbidden"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_administrator_without_a_fresh_sign_in_lists_the_spaces_a_rule_shares_with_them() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let admin = f.app.store.user_by_name("admin").await.unwrap().unwrap();
    let shared = make_space(&f, &owner, "shared").await;
    make_space(&f, &owner, "other").await;
    rule(&f, &shared, admin.id, SpaceRole::Viewer).await;
    let stale = dashboard_token(&f, "admin", 20 * MINUTE).await;
    let listed = get(&f, "/api/v1/spaces", &stale).await.json();
    let names: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["shared"]);
}
