//! No account gives more than it holds, and the administrators stay (design
//! `roles.md`, AC-16 to AC-19, AC-45 and AC-50; journey CUJ-R3).

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_hub::api::{self, Ctx, ErrorMark};
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_store::model::{Group, SpaceRole};
use openseat_store::repo::{AccessRepo, GroupRepo, SpaceRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use openseat_types::id::{GroupId, UserId};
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
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n{1}{2}{3}",
        dir.display(),
        backends,
        database,
        extra,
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
    fixture_with("").await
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

/// A request with a body (and `If-Match` when a revision is given).
async fn call(
    fixture: &Fixture,
    method: &str,
    path: &str,
    token: &str,
    revision: Option<i64>,
    body: serde_json::Value,
) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(revision) = revision {
        request = request.header(header::IF_MATCH, revision.to_string());
    }
    let mut request = request.body(Body::from(body.to_string())).unwrap();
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

/// A local group with these members.
async fn group_of(fixture: &Fixture, name: &str, members: &[UserId]) -> Group {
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
    for member in members {
        store.add_group_member(group.id, *member, 0).await.unwrap();
    }
    fixture.app.auth.cache().invalidate_groups();
    group
}

/// The server role `account-manager` (users and groups, and the right to
/// make spaces) held by a new account `name`; its token and id.
async fn manager(f: &Fixture, name: &str) -> (String, UserId) {
    let made = call(
        f,
        "POST",
        "/api/v1/roles",
        &f.admin,
        None,
        serde_json::json!({
            "kind": "server", "name": "account-manager",
            "permissions": [
                "server.users.read", "server.users.manage", "server.groups.manage",
                "server.spaces.create"
            ],
            "reach": "*"
        }),
    )
    .await;
    // The second manager shares the role of the first.
    let key = if made.status == StatusCode::CREATED {
        made.json()["key"].as_str().unwrap().to_owned()
    } else {
        let all = get(f, "/api/v1/roles?kind=server", &f.admin).await.json();
        all["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "account-manager")
            .unwrap()["key"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (token, id) = account(f, name, "viewer").await;
    let _ = &token;
    let mut user = f.app.store.user(id).await.unwrap().unwrap();
    user.role = openseat_store::model::ServerRole::parse(&key).expect("a custom key");
    f.app.store.update_user(&user).await.unwrap();
    f.app.auth.cache().invalidate_user(id);
    (token, id)
}

async fn revision_of(f: &Fixture, name: &str) -> i64 {
    f.app
        .store
        .user_by_name(name)
        .await
        .unwrap()
        .unwrap()
        .revision
}

async fn id_of(f: &Fixture, name: &str) -> UserId {
    f.app.store.user_by_name(name).await.unwrap().unwrap().id
}

/// The account as a browser session holds it: its own role and no token
/// scope.
async fn session_of(f: &Fixture, name: &str) -> openseat_auth::Principal {
    let signed_in = f
        .app
        .auth
        .sign_in(name, PASSWORD, [127, 0, 0, 1].into())
        .await
        .unwrap();
    f.app
        .auth
        .authenticate_session(&signed_in.value, Some([127, 0, 0, 1].into()))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cuj_r3_an_account_manager_cannot_become_an_administrator() {
    let f = fixture().await;
    manager(&f, "mgr").await;
    account(&f, "pub-plain", "publisher").await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    make_space(&f, &owner, "sales").await;
    let mgr = session_of(&f, "mgr").await;
    let auth = &f.app.auth;

    // A publisher who owns nothing holds no more than the manager.
    let plain = id_of(&f, "pub-plain").await;
    auth.reset_password(&mgr, plain, revision_of(&f, "pub-plain").await)
        .await
        .unwrap();
    // A publisher who owns `sales` holds a space the manager does not: the
    // sign-in of that person is not the manager's to take.
    let who = id_of(&f, "pub-owner").await;
    let refused = auth
        .reset_password(&mgr, who, revision_of(&f, "pub-owner").await)
        .await
        .unwrap_err();
    assert_eq!(refused.code.as_str(), "role.target_exceeds", "{refused:?}");
    assert!(
        refused.message.contains("holds more than you do"),
        "{}",
        refused.message
    );
    // An administrator holds more than the manager.
    let admin = id_of(&f, "admin").await;
    let refused = auth
        .reset_password(&mgr, admin, revision_of(&f, "admin").await)
        .await
        .unwrap_err();
    assert_eq!(refused.code.as_str(), "role.target_exceeds");
    // An administrator may.
    let root = session_of(&f, "admin").await;
    auth.reset_password(&root, who, revision_of(&f, "pub-owner").await)
        .await
        .unwrap();
    // The other acts count the server side alone: the owner of `sales` is
    // disabled and enabled by the manager.
    for disabled in [true, false] {
        auth.update_user(
            &mgr,
            who,
            revision_of(&f, "pub-owner").await,
            openseat_auth::admin::UserChange {
                disabled: Some(disabled),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    // Nobody is given `admin` by the manager, by a change or at creation.
    let given = auth
        .update_user(
            &mgr,
            plain,
            revision_of(&f, "pub-plain").await,
            openseat_auth::admin::UserChange {
                role: Some(openseat_store::model::ServerRole::Admin),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(given.code.as_str(), "role.not_held", "{given:?}");
    assert!(
        given.message.contains("server.roles.manage"),
        "{}",
        given.message
    );
    let made = auth
        .create_user(
            &mgr,
            "new-admin",
            None,
            openseat_store::model::ServerRole::Admin,
        )
        .await
        .unwrap_err();
    assert_eq!(made.code.as_str(), "role.not_held");
    assert!(
        f.app
            .store
            .user_by_name("new-admin")
            .await
            .unwrap()
            .is_none()
    );
    // A role the manager holds is given.
    auth.create_user(
        &mgr,
        "new-publisher",
        None,
        openseat_store::model::ServerRole::Publisher,
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rule_beyond_the_actors_own_is_neither_given_nor_changed() {
    use openseat_store::model::Principal as Rule;
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    account(&f, "pub-member", "publisher").await;
    account(&f, "pub-other", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    let made = call(
        &f,
        "POST",
        "/api/v1/roles",
        &f.admin,
        None,
        serde_json::json!({
            "kind": "space", "name": "access-clerk",
            "permissions": ["space.open", "space.access.manage", "space.deploy"]
        }),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    let key = made.json()["key"].as_str().unwrap().to_owned();
    account(&f, "pub-clerk", "publisher").await;
    let clerk_id = id_of(&f, "pub-clerk").await;
    let (member, other) = (id_of(&f, "pub-member").await, id_of(&f, "pub-other").await);
    f.app
        .store
        .put_access_rule(&openseat_store::model::AccessRule {
            created_at: 0,
            space_id: sales.id,
            principal: Rule::User(clerk_id),
            role: SpaceRole::parse(&key).unwrap(),
            galaxy_bound: false,
        })
        .await
        .unwrap();
    f.app.auth.cache().invalidate(sales.id);
    let clerk = session_of(&f, "pub-clerk").await;
    let owner = session_of(&f, "pub-owner").await;
    let auth = &f.app.auth;
    let private = openseat_types::project::Visibility::Private;
    let revision = || async { f.app.store.space(sales.id).await.unwrap().unwrap().revision };
    let own = (Rule::User(clerk_id), SpaceRole::parse(&key).unwrap());

    // The clerk gives `collaborator`, which holds permissions it does not.
    let refused = auth
        .set_access(
            &clerk,
            sales.id,
            revision().await,
            private,
            &[(Rule::User(member), SpaceRole::Collaborator), own],
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code.as_str(), "role.not_held", "{refused:?}");
    // It gives its own role, which it holds.
    auth.set_access(
        &clerk,
        sales.id,
        revision().await,
        private,
        &[(Rule::User(member), SpaceRole::parse(&key).unwrap()), own],
        &[],
    )
    .await
    .unwrap();
    // The owner gives `owner` to another: allowed.
    auth.set_access(
        &owner,
        sales.id,
        revision().await,
        private,
        &[(Rule::User(other), SpaceRole::Owner), own],
        &[],
    )
    .await
    .unwrap();
    // The clerk cannot lower the new owner: that rule is beyond its own.
    let refused = auth
        .set_access(
            &clerk,
            sales.id,
            revision().await,
            private,
            &[(Rule::User(other), SpaceRole::Viewer), own],
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code.as_str(), "role.not_held", "{refused:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_holds_admin_only_while_the_key_is_on_and_administrators_do_not_leave_it() {
    let f = fixture().await;
    let (_plain, plain_id) = account(&f, "pub-plain", "publisher").await;
    let admins = group_of(&f, "admins", &[plain_id]).await;
    let root = session_of(&f, "admin").await;
    // The key is off in this Hub: a group does not hold `admin`.
    let refused = f
        .app
        .auth
        .set_group_role(&root, admins.id, admins.revision, Some("admin"))
        .await
        .unwrap_err();
    assert_eq!(refused.code.as_str(), "role.invalid", "{refused:?}");
    assert!(refused.message.contains("admin"), "{}", refused.message);
    // A role below the actor's own is given and read back.
    let given = f
        .app
        .auth
        .set_group_role(&root, admins.id, admins.revision, Some("publisher"))
        .await
        .unwrap();
    assert_eq!(given.name, "admins");
    // A role that does not exist.
    let missing = f
        .app
        .auth
        .set_group_role(&root, admins.id, given.revision, Some("nobody"))
        .await
        .unwrap_err();
    assert_eq!(missing.code.as_str(), "role.not_found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managing_a_group_gives_nothing_beyond_the_actors_own() {
    let f = fixture().await;
    manager(&f, "mgr").await;
    account(&f, "pub-plain", "publisher").await;
    let plain = id_of(&f, "pub-plain").await;
    let admin = id_of(&f, "admin").await;
    let staff = group_of(&f, "staff", &[]).await;
    let mgr = session_of(&f, "mgr").await;
    let auth = &f.app.auth;
    // The manager adds an account that holds no more than it does.
    let staff = auth
        .update_group(&mgr, staff.id, staff.revision, "staff", &[plain])
        .await
        .unwrap();
    // An administrator is not added to a group by the manager.
    let refused = auth
        .update_group(&mgr, staff.id, staff.revision, "staff", &[plain, admin])
        .await
        .unwrap_err();
    assert_eq!(refused.code.as_str(), "role.target_exceeds", "{refused:?}");
}

// A regression check of the whole path only: the two writes may not overlap
// here, so this test can pass without the guard. The guard itself, a count
// and a write in one step, is proved by the store's conformance test
// `concurrency::two_administrators_cannot_take_each_other_away`, which runs
// on SQLite and on PostgreSQL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_administrators_who_remove_each_others_admin_leave_one() {
    use openseat_auth::admin::UserChange;
    use openseat_store::model::ServerRole;
    let f = fixture().await;
    account(&f, "admin2", "admin").await;
    let first = session_of(&f, "admin").await;
    let second = session_of(&f, "admin2").await;
    let (id_one, id_two) = (id_of(&f, "admin").await, id_of(&f, "admin2").await);
    let (rev_one, rev_two) = (
        revision_of(&f, "admin").await,
        revision_of(&f, "admin2").await,
    );
    let demote = UserChange {
        role: Some(ServerRole::Viewer),
        ..Default::default()
    };
    // Each removes the other's `admin` at the same moment.
    let (a, b) = tokio::join!(
        f.app
            .auth
            .update_user(&first, id_two, rev_two, demote.clone()),
        f.app.auth.update_user(&second, id_one, rev_one, demote),
    );
    let left = openseat_store::repo::UserRepo::list_users(&f.app.store)
        .await
        .unwrap()
        .into_iter()
        .filter(|u| u.role == ServerRole::Admin && !u.disabled)
        .count();
    assert!(left >= 1, "no administrator was left: {a:?} {b:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_administrator_by_a_group_does_not_lose_admin_by_their_own_act() {
    // The key is on: a group may hold `admin`.
    let f = fixture_with("\n[auth]\ngroups_may_hold_admin = true\n").await;
    let (_, boss_id) = account(&f, "boss", "viewer").await;
    let bosses = group_of(&f, "bosses", &[boss_id]).await;
    let root = session_of(&f, "admin").await;
    let auth = &f.app.auth;
    let held = auth
        .set_group_role(&root, bosses.id, bosses.revision, Some("admin"))
        .await
        .unwrap();
    let boss = session_of(&f, "boss").await;
    // Taking the role from the group they hold it by, leaving the group and
    // deleting the group all take `admin` from the actor: refused.
    for refused in [
        auth.set_group_role(&boss, bosses.id, held.revision, None)
            .await
            .map(|_| ()),
        auth.update_group(&boss, bosses.id, held.revision, "bosses", &[])
            .await
            .map(|_| ()),
        auth.delete_group(&boss, bosses.id, held.revision).await,
    ] {
        assert_eq!(refused.unwrap_err().code.as_str(), "user.self_lockout");
    }
    // Another administrator may.
    auth.set_group_role(&root, bosses.id, held.revision, None)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_are_recorded_once_a_minute_for_each_actor() {
    use openseat_store::repo::EventRepo;
    let f = fixture().await;
    manager(&f, "mgr").await;
    account(&f, "pub-plain", "publisher").await;
    let mgr = session_of(&f, "mgr").await;
    let plain = id_of(&f, "pub-plain").await;
    for _ in 0..3 {
        let refused = f
            .app
            .auth
            .update_user(
                &mgr,
                plain,
                revision_of(&f, "pub-plain").await,
                openseat_auth::admin::UserChange {
                    role: Some(openseat_store::model::ServerRole::Admin),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code.as_str(), "role.not_held");
    }
    let mut count = 0;
    for _ in 0..30 {
        let events = f.app.store.list_events(None, None, 200).await.unwrap();
        count = events.iter().filter(|e| e.kind == "role.denied").count();
        if count > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    // Let a late second event show itself before the count is read.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let events = f.app.store.list_events(None, None, 200).await.unwrap();
    count = count.max(events.iter().filter(|e| e.kind == "role.denied").count());
    assert_eq!(count, 1, "one `role.denied` a minute for each actor");
}

// ------------------------------------------- a narrowed token (AC6, D6) ----

/// A token made by `maker` with these entries.
async fn narrow_token(f: &Fixture, maker: &str, entries: &[&str]) -> String {
    let made = call(
        f,
        "POST",
        "/api/v1/tokens",
        maker,
        None,
        serde_json::json!({"label": "narrow", "scopes": entries}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    made.json()["value"].as_str().unwrap().to_owned()
}

/// The status of making an account with this server role.
async fn create_account(f: &Fixture, token: &str, name: &str, role: &str) -> Answer {
    call(
        f,
        "POST",
        "/api/v1/users",
        token,
        None,
        serde_json::json!({"name": name, "role": role}),
    )
    .await
}

async fn reset(f: &Fixture, token: &str, name: &str) -> Answer {
    let revision = revision_of(f, name).await;
    call(
        f,
        "PATCH",
        &format!("/api/v1/users/{name}"),
        token,
        Some(revision),
        serde_json::json!({"reset_password": true}),
    )
    .await
}

/// `PUT /spaces/sales/access` with these rules and this visibility.
async fn put_access(f: &Fixture, token: &str, visibility: &str, rules: &[(&str, &str)]) -> Answer {
    let revision = f
        .app
        .store
        .space_by_name("sales")
        .await
        .unwrap()
        .unwrap()
        .revision;
    let rules: Vec<serde_json::Value> = rules
        .iter()
        .map(|(who, role)| {
            serde_json::json!({"principal_kind": "user", "principal": who, "role": role})
        })
        .collect();
    call(
        f,
        "PUT",
        "/api/v1/spaces/sales/access",
        token,
        Some(revision),
        serde_json::json!({"visibility": visibility, "rules": rules}),
    )
    .await
}

/// The actors of the `role.denied` events, once they are written.
async fn denied_actors(f: &Fixture, wanted: usize) -> usize {
    use openseat_store::repo::EventRepo;
    let mut actors = std::collections::BTreeSet::new();
    for _ in 0..30 {
        let events = f.app.store.list_events(None, None, 500).await.unwrap();
        actors = events
            .iter()
            .filter(|e| e.kind == "role.denied")
            .filter_map(|e| e.actor_id.map(|id| id.to_string()))
            .collect();
        if actors.len() >= wanted {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    actors.len()
}

// --------------------------- the account manager through the API (G-4) ----

/// The configuration of a provider that identities are linked to. Nobody
/// signs in through it here, so it needs no secret that can be read.
const PROVIDER: &str = "\n[[auth.providers]]\nid = \"corp\"\nname = \"Example Corp\"\n\
     type = \"oidc\"\nissuer = \"https://idp.example.test\"\nclient_id = \"hub\"\n\
     client_secret_file = \"/nonexistent\"\n";

/// A token of the account manager `name` for all the manager holds.
async fn manager_token(f: &Fixture, name: &str) -> String {
    use openseat_types::api::tokens::ScopeEntry;
    manager(f, name).await;
    let scopes = [
        "server.users.read",
        "server.users.manage",
        "server.groups.manage",
        "server.spaces.create",
    ];
    f.app
        .auth
        .create_token(
            &session_of(f, name).await,
            openseat_auth::token::NewToken {
                label: "manager".to_owned(),
                scopes: scopes
                    .iter()
                    .map(|scope| ScopeEntry::parse_asked(scope).unwrap())
                    .collect(),
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap()
        .value
}

/// A custom role made by the administrator; its key.
async fn role_key(f: &Fixture, kind: &str, name: &str, permissions: &[&str]) -> String {
    let made = call(
        f,
        "POST",
        "/api/v1/roles",
        &f.admin,
        None,
        serde_json::json!({"kind": kind, "name": name, "permissions": permissions}),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    made.json()["key"].as_str().unwrap().to_owned()
}

/// A group made by the administrator, with a server role.
async fn group_with(f: &Fixture, name: &str, members: &[&str], role: &str) {
    let made = call(
        f,
        "POST",
        "/api/v1/groups",
        &f.admin,
        None,
        serde_json::json!({"name": name, "members": members, "role": role}),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
}

/// `PUT /groups/{name}` with these members and the role left as it is.
async fn put_members(f: &Fixture, token: &str, name: &str, members: &[&str]) -> Answer {
    let path = format!("/api/v1/groups/{name}");
    let revision = get(f, &path, &f.admin).await.json()["revision"].as_i64();
    call(
        f,
        "PUT",
        &path,
        token,
        revision,
        serde_json::json!({"name": name, "members": members}),
    )
    .await
}

async fn link(f: &Fixture, token: &str, name: &str) -> Answer {
    call(
        f,
        "POST",
        &format!("/api/v1/users/{name}/identities"),
        token,
        None,
        serde_json::json!({"provider": "corp", "subject": format!("sub-{name}")}),
    )
    .await
}

async fn disable(f: &Fixture, token: &str, name: &str, disabled: bool) -> Answer {
    call(
        f,
        "PATCH",
        &format!("/api/v1/users/{name}"),
        token,
        Some(revision_of(f, name).await),
        serde_json::json!({"disabled": disabled}),
    )
    .await
}

async fn delete_account(f: &Fixture, token: &str, name: &str) -> Answer {
    let path = format!("/api/v1/users/{name}");
    send(f, "DELETE", &path, token, Body::empty()).await
}

/// The details of the `role.denied` events of the account `name`.
async fn denials_of(f: &Fixture, name: &str) -> Vec<serde_json::Value> {
    use openseat_store::repo::EventRepo;
    let actor = Some(id_of(f, name).await);
    f.app.events.flush().await;
    let events = f.app.store.list_events(None, None, 500).await.unwrap();
    events
        .into_iter()
        .filter(|e| e.kind == "role.denied" && e.actor_id == actor)
        .map(|e| e.detail)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_manager_does_not_join_a_group_that_holds_admin() {
    let f = fixture_with("\n[auth]\ngroups_may_hold_admin = true\n").await;
    let mgr = manager_token(&f, "mgr").await;
    group_with(&f, "admins", &[], "admin").await;
    let refused = put_members(&f, &mgr, "admins", &["mgr"]).await;
    assert_eq!(
        refused.outcome(),
        (403, Some("role.not_held")),
        "{:?}",
        refused.json()
    );
    let group = get(&f, "/api/v1/groups/admins", &f.admin).await.json();
    assert_eq!(group["members"], serde_json::json!([]), "{group}");
    let user = get(&f, "/api/v1/users/mgr", &f.admin).await.json();
    assert_eq!(
        user["roles"],
        serde_json::json!([{"name": "account-manager", "via": "direct"}])
    );
    // A group whose role the manager holds takes the manager.
    group_with(&f, "publishers", &[], "publisher").await;
    let joined = put_members(&f, &mgr, "publishers", &["mgr"]).await;
    assert_eq!(joined.outcome(), (200, None), "{:?}", joined.json());
    // An administrator adds the manager to the group that holds `admin`.
    let joined = put_members(&f, &f.admin, "admins", &["mgr"]).await;
    assert_eq!(joined.outcome(), (200, None), "{:?}", joined.json());
}

/// AC-45: who may take over a sign-in holds all that the person holds, in
/// every space. A linked identity and a replaced password are both that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_manager_takes_over_no_sign_in_that_holds_more() {
    use openseat_store::model::Principal as Rule;
    let f = fixture_with(PROVIDER).await;
    let mgr = manager_token(&f, "mgr").await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    let (_, member) = account(&f, "pub-member", "publisher").await;
    f.app
        .store
        .put_access_rule(&openseat_store::model::AccessRule {
            created_at: 0,
            space_id: sales.id,
            principal: Rule::User(member),
            role: SpaceRole::Collaborator,
            galaxy_bound: false,
        })
        .await
        .unwrap();
    f.app.auth.cache().invalidate(sales.id);
    account(&f, "watcher", "viewer").await;
    role_key(&f, "server", "status-reader", &["server.status.read"]).await;
    group_with(&f, "watchers", &["watcher"], "status-reader").await;
    account(&f, "pub-plain", "publisher").await;

    // The owner of a space, a collaborator by a rule, a member of a group
    // whose role reads the server's status, and an administrator.
    for name in ["pub-owner", "pub-member", "watcher", "admin"] {
        let before = f.app.store.user_by_name(name).await.unwrap().unwrap();
        for refused in [link(&f, &mgr, name).await, reset(&f, &mgr, name).await] {
            assert_eq!(
                refused.outcome(),
                (403, Some("role.target_exceeds")),
                "{name}: {:?}",
                refused.json()
            );
        }
        // Nothing changed.
        let path = format!("/api/v1/users/{name}/identities");
        let linked = get(&f, &path, &f.admin).await.json();
        assert_eq!(linked, serde_json::json!([]), "{name}");
        let after = f.app.store.user_by_name(name).await.unwrap().unwrap();
        assert_eq!(after, before, "{name}");
    }
    // An administrator then does it.
    for name in ["pub-owner", "pub-member", "watcher"] {
        let done = link(&f, &f.admin, name).await;
        assert_eq!(done.outcome(), (201, None), "{name}: {:?}", done.json());
        let done = reset(&f, &f.admin, name).await;
        assert_eq!(done.outcome(), (200, None), "{name}: {:?}", done.json());
    }
    // A publisher who owns nothing holds no more than the manager.
    let done = link(&f, &mgr, "pub-plain").await;
    assert_eq!(done.outcome(), (201, None), "{:?}", done.json());
    assert_eq!(done.json()["provider"], "corp");
    assert_eq!(done.json()["subject"], "sub-pub-plain");
    let linked = get(&f, "/api/v1/users/pub-plain/identities", &mgr).await;
    assert_eq!(linked.json(), serde_json::json!([done.json()]));
    let done = reset(&f, &mgr, "pub-plain").await;
    assert_eq!(done.outcome(), (200, None), "{:?}", done.json());
}

/// The acts that take over nobody's sign-in count what the account holds of
/// the server, and what its groups give is part of that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_manager_disables_nobody_whose_group_gives_more() {
    let f = fixture().await;
    let mgr = manager_token(&f, "mgr").await;
    account(&f, "auditor", "viewer").await;
    role_key(&f, "server", "event-reader", &["server.events.read"]).await;
    group_with(&f, "auditors", &["auditor"], "event-reader").await;
    let refused = disable(&f, &mgr, "auditor", true).await;
    assert_eq!(
        refused.outcome(),
        (403, Some("role.target_exceeds")),
        "{:?}",
        refused.json()
    );
    let user = get(&f, "/api/v1/users/auditor", &f.admin).await.json();
    assert_eq!(user["disabled"], false);
    // An administrator does it, and the manager does once the account has
    // left the group.
    for disabled in [true, false] {
        let done = disable(&f, &f.admin, "auditor", disabled).await;
        assert_eq!(done.outcome(), (200, None), "{:?}", done.json());
        assert_eq!(done.json()["disabled"], disabled);
    }
    let left = put_members(&f, &f.admin, "auditors", &[]).await;
    assert_eq!(left.outcome(), (200, None), "{:?}", left.json());
    let done = disable(&f, &mgr, "auditor", true).await;
    assert_eq!(done.outcome(), (200, None), "{:?}", done.json());
}

/// An account that owns a space is deleted by nobody, whatever they hold:
/// the space would have no owner. The manager may disable it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_that_owns_a_space_is_disabled_and_not_deleted() {
    let f = fixture().await;
    let mgr = manager_token(&f, "mgr").await;
    let (owner, owner_id) = account(&f, "pub-owner", "publisher").await;
    account(&f, "pub-plain", "publisher").await;
    make_space(&f, &owner, "sales").await;
    for token in [&mgr, &f.admin] {
        let refused = delete_account(&f, token, "pub-owner").await;
        assert_eq!(
            refused.outcome(),
            (409, Some("conflict.revision")),
            "{:?}",
            refused.json()
        );
        let message = refused.json()["message"].as_str().unwrap().to_owned();
        assert!(message.contains("a space it owns"), "{message}");
        assert!(message.contains("Disable the account instead"), "{message}");
    }
    let kept = f.app.store.user(owner_id).await.unwrap().unwrap();
    assert!(!kept.disabled);
    let done = disable(&f, &mgr, "pub-owner", true).await;
    assert_eq!(done.outcome(), (200, None), "{:?}", done.json());
    // The manager deletes a publisher who owns nothing.
    let gone = delete_account(&f, &mgr, "pub-plain").await;
    assert_eq!(gone.outcome(), (204, None));
    assert_eq!(f.app.store.user_by_name("pub-plain").await.unwrap(), None);
}

/// Section 10 of the design: `role.denied` has the act, the target and the
/// permissions missing. The refusal names them too (section 4). Each case
/// has a manager of its own, since one actor's refusals are recorded once a
/// minute.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_names_what_is_missing_and_so_does_its_event() {
    use openseat_store::model::Principal as Rule;
    let f = fixture_with(PROVIDER).await;
    let ops = role_key(&f, "server", "ops", &["server.status.read"]).await;
    account(&f, "pub-plain", "publisher").await;

    // A role beyond the manager's.
    let mgr = manager_token(&f, "mgr-one").await;
    let refused = call(
        &f,
        "PATCH",
        "/api/v1/users/pub-plain",
        &mgr,
        Some(revision_of(&f, "pub-plain").await),
        serde_json::json!({"role": "ops"}),
    )
    .await;
    assert_eq!(refused.outcome(), (403, Some("role.not_held")));
    assert_eq!(
        denials_of(&f, "mgr-one").await,
        [serde_json::json!({
            "act": "user.update", "target": "pub-plain", "missing": "server.status.read"
        })]
    );

    // An account that holds more of the server.
    let (_, watcher) = account(&f, "watcher", "viewer").await;
    let mut user = f.app.store.user(watcher).await.unwrap().unwrap();
    user.role = openseat_store::model::ServerRole::parse(&ops).unwrap();
    f.app.store.update_user(&user).await.unwrap();
    f.app.auth.cache().invalidate_user(watcher);
    let mgr = manager_token(&f, "mgr-two").await;
    let refused = disable(&f, &mgr, "watcher", true).await;
    assert_eq!(refused.outcome(), (403, Some("role.target_exceeds")));
    assert_eq!(
        refused.json()["message"],
        "`watcher` holds more than you do here: server.status.read. Only someone who holds as much, \
         such as an administrator, can do this."
    );
    assert_eq!(
        denials_of(&f, "mgr-two").await,
        [serde_json::json!({
            "act": "user.update", "target": "watcher", "missing": "server.status.read"
        })]
    );

    // An account that holds more in a space: the space is not named, since
    // the manager may not see it.
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    let reader = role_key(
        &f,
        "space",
        "log-reader",
        &["space.logs.read", "space.open"],
    )
    .await;
    f.app
        .store
        .put_access_rule(&openseat_store::model::AccessRule {
            created_at: 0,
            space_id: sales.id,
            principal: Rule::User(id_of(&f, "pub-plain").await),
            role: SpaceRole::parse(&reader).unwrap(),
            galaxy_bound: false,
        })
        .await
        .unwrap();
    f.app.auth.cache().invalidate(sales.id);
    let mgr = manager_token(&f, "mgr-three").await;
    let refused = link(&f, &mgr, "pub-plain").await;
    assert_eq!(refused.outcome(), (403, Some("role.target_exceeds")));
    let message = refused.json()["message"].as_str().unwrap().to_owned();
    assert!(
        message.contains(": space.logs.read, space.open."),
        "{message}"
    );
    assert!(!message.contains("sales"), "{message}");
    assert_eq!(
        denials_of(&f, "mgr-three").await,
        [serde_json::json!({
            "act": "user.link_identity", "target": "pub-plain",
            "missing": "space.logs.read, space.open"
        })]
    );
    // The manager may hold them in another space.
    assert!(
        message.contains("not in every space or galaxy where `pub-plain` does"),
        "{message}"
    );

    // An administrator: permissions, and the role itself.
    // There are two, so that it is not the last one that is refused.
    account(&f, "admin2", "admin").await;
    let mgr = manager_token(&f, "mgr-four").await;
    let refused = disable(&f, &mgr, "admin2", true).await;
    assert_eq!(refused.outcome(), (403, Some("role.target_exceeds")));
    let message = refused.json()["message"].as_str().unwrap().to_owned();
    assert!(message.contains(" and the role `admin`. "), "{message}");
    let denied = denials_of(&f, "mgr-four").await;
    assert_eq!(denied.len(), 1, "{denied:?}");
    let missing = denied[0]["missing"].as_str().unwrap();
    assert!(missing.contains("server.roles.manage, "), "{missing}");
    assert!(missing.ends_with(", admin"), "{missing}");
}

/// The accounts and spaces of the two tests of a narrowed token: `sales` of
/// `pub-owner`, the server role `account-manager`, the groups `staff` (no
/// rule) and `readers` (a rule in `sales`).
async fn narrowed_fixture() -> (Fixture, String) {
    use openseat_store::model::Principal as Rule;
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    account(&f, "vwr", "viewer").await;
    account(&f, "pub-plain", "publisher").await;
    manager(&f, "mgr").await;
    let sales = make_space(&f, &owner, "sales").await;
    group_of(&f, "staff", &[]).await;
    let readers = group_of(&f, "readers", &[]).await;
    f.app
        .store
        .put_access_rule(&openseat_store::model::AccessRule {
            created_at: 0,
            space_id: sales.id,
            principal: Rule::Group(readers.id),
            role: SpaceRole::Viewer,
            galaxy_bound: false,
        })
        .await
        .unwrap();
    (f, owner)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrowed_token_gives_nothing_beyond_its_scope() {
    let (f, owner) = narrowed_fixture().await;
    let not_held = (403, Some("role.not_held"));

    // Server permissions to read and manage users, and nothing else.
    let users = narrow_token(&f, &f.admin, &["server.users.read", "server.users.manage"]).await;
    let made = create_account(&f, &users, "new-viewer", "viewer").await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    for role in ["publisher", "admin", "account-manager"] {
        let refused = create_account(&f, &users, "new-strong", role).await;
        assert_eq!(refused.outcome(), not_held, "{role}: {:?}", refused.json());
    }
    assert!(
        f.app
            .store
            .user_by_name("new-strong")
            .await
            .unwrap()
            .is_none()
    );
    let refused = reset(&f, &users, "pub-owner").await;
    assert_eq!(refused.outcome(), (403, Some("role.target_exceeds")));
    let made = reset(&f, &users, "vwr").await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.json());

    // Groups: no role beyond the scope, and no rule in a space beyond it.
    let groups = narrow_token(&f, &f.admin, &["server.groups.manage"]).await;
    for (name, body) in [
        (
            "staff",
            serde_json::json!({"name": "staff", "members": [], "role": "publisher"}),
        ),
        (
            "readers",
            serde_json::json!({"name": "readers", "members": ["vwr"]}),
        ),
    ] {
        let revision = f
            .app
            .store
            .list_groups()
            .await
            .unwrap()
            .into_iter()
            .find(|g| g.name == name)
            .unwrap()
            .revision;
        let path = format!("/api/v1/groups/{name}");
        let refused = call(&f, "PUT", &path, &groups, Some(revision), body).await;
        assert_eq!(refused.outcome(), not_held, "{name}: {:?}", refused.json());
    }

    // Roles: nothing is added beyond the scope; removing is free.
    let roles = narrow_token(&f, &f.admin, &["server.roles.manage"]).await;
    let role = serde_json::json!({
        "kind": "space", "name": "clerk", "permissions": ["space.open"]
    });
    let refused = call(&f, "POST", "/api/v1/roles", &roles, None, role.clone()).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());
    let mut wider = role;
    wider["permissions"] = serde_json::json!(["space.open", "space.logs.read"]);
    let made = call(&f, "POST", "/api/v1/roles", &f.admin, None, wider).await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let patch = |permissions: &[&str]| serde_json::json!({ "permissions": permissions });
    let path = "/api/v1/roles/space/clerk";
    let added = patch(&["space.open", "space.logs.read", "space.runs.read"]);
    let refused = call(&f, "PATCH", path, &roles, Some(1), added).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());
    let made = call(&f, "PATCH", path, &roles, Some(1), patch(&["space.open"])).await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.json());
    // Nor does a delete move holders to a role beyond the scope.
    let spare = serde_json::json!({
        "kind": "space", "name": "spare", "permissions": ["space.open"]
    });
    let made = call(&f, "POST", "/api/v1/roles", &f.admin, None, spare).await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let revision = f
        .app
        .store
        .space_by_name("sales")
        .await
        .unwrap()
        .unwrap()
        .revision;
    let rules = serde_json::json!({"visibility": "private", "rules": [
        {"principal_kind": "user", "principal": "pub-plain", "role": "clerk"}
    ]});
    let made = call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        Some(revision),
        rules,
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.json());
    let path = "/api/v1/roles/space/clerk?replace_with=owner";
    let refused = send(&f, "DELETE", path, &roles, Body::empty()).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());

    // A rule and a visibility in a space, by the owner's narrowed token.
    let manage = narrow_token(&f, &owner, &["space.access.manage:sales"]).await;
    let kept = [("pub-plain", "clerk")];
    let refused = put_access(
        &f,
        &manage,
        "private",
        &[("pub-plain", "clerk"), ("vwr", "collaborator")],
    )
    .await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());
    let refused = put_access(&f, &manage, "all_users", &kept).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());
    let whole = narrow_token(&f, &owner, &["space-role:owner:sales"]).await;
    let made = put_access(
        &f,
        &whole,
        "private",
        &[("pub-plain", "clerk"), ("vwr", "collaborator")],
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.json());
    let made = put_access(&f, &whole, "all_users", &kept).await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.json());

    // Each actor's refusals are recorded (one a minute for each).
    assert_eq!(denied_actors(&f, 2).await, 2);
}

/// Reach caps what the rules of every space give. Widening it, for a role
/// or for an account, takes a scope that covers every space, not only the
/// permission to manage roles, users or groups (AC-18).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrowed_token_does_not_widen_reach() {
    let (f, _) = narrowed_fixture().await;
    let not_held = (403, Some("role.not_held"));
    let server_role = |name: &str, reach: &str| {
        serde_json::json!({
            "kind": "server", "name": name, "permissions": [], "reach": reach
        })
    };
    for (name, reach) in [("helper", "viewer"), ("wide", "*")] {
        let body = server_role(name, reach);
        let made = call(&f, "POST", "/api/v1/roles", &f.admin, None, body).await;
        assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    }

    // The role itself.
    let roles = narrow_token(&f, &f.admin, &["server.roles.manage"]).await;
    let path = "/api/v1/roles/server/helper";
    let widen = serde_json::json!({"reach": "*"});
    let refused = call(&f, "PATCH", path, &roles, Some(1), widen.clone()).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());
    let body = server_role("other-wide", "*");
    let refused = call(&f, "POST", "/api/v1/roles", &roles, None, body).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());

    // One account: its own role, and a group's.
    let users = narrow_token(&f, &f.admin, &["server.users.read", "server.users.manage"]).await;
    let made = create_account(&f, &users, "new-viewer", "viewer").await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let user = "/api/v1/users/new-viewer";
    let revision = get(&f, user, &f.admin).await.json()["revision"]
        .as_i64()
        .unwrap();
    let change = serde_json::json!({"role": "wide"});
    let refused = call(&f, "PATCH", user, &users, Some(revision), change.clone()).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());

    let groups = narrow_token(&f, &f.admin, &["server.groups.manage"]).await;
    let body = serde_json::json!({"name": "lifted", "members": ["new-viewer"], "role": "wide"});
    let refused = call(&f, "POST", "/api/v1/groups", &groups, None, body).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());
    let body = serde_json::json!({"name": "lifts", "members": [], "role": "wide"});
    let made = call(&f, "POST", "/api/v1/groups", &f.admin, None, body).await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let group = f
        .app
        .store
        .list_groups()
        .await
        .unwrap()
        .into_iter()
        .find(|g| g.name == "lifts")
        .unwrap();
    let path = "/api/v1/groups/lifts";
    let join = serde_json::json!({"name": "lifts", "members": ["new-viewer"]});
    let refused = call(&f, "PUT", path, &groups, Some(group.revision), join.clone()).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());

    // A role set on a group that has members already.
    let body = serde_json::json!({"name": "still", "members": ["new-viewer"]});
    let made = call(&f, "POST", "/api/v1/groups", &f.admin, None, body).await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let still = f
        .app
        .store
        .list_groups()
        .await
        .unwrap()
        .into_iter()
        .find(|g| g.name == "still")
        .unwrap();
    let body = serde_json::json!({"name": "still", "members": ["new-viewer"], "role": "wide"});
    let set = "/api/v1/groups/still";
    let refused = call(&f, "PUT", set, &groups, Some(still.revision), body).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());

    // A delete that moves holders to a role of wider reach.
    let body = server_role("narrow", "viewer");
    let made = call(&f, "POST", "/api/v1/roles", &f.admin, None, body).await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let made = create_account(&f, &f.admin, "holder", "narrow").await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let gone = "/api/v1/roles/server/narrow?replace_with=wide";
    let refused = send(&f, "DELETE", gone, &roles, Body::empty()).await;
    assert_eq!(refused.outcome(), not_held, "{:?}", refused.json());

    // The whole credential does all of it.
    let made = call(&f, "PUT", path, &f.admin, Some(group.revision), join).await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.json());
    let made = call(&f, "PATCH", user, &f.admin, Some(revision), change).await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.json());
    let path = "/api/v1/roles/server/helper";
    let made = call(&f, "PATCH", path, &f.admin, Some(1), widen).await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.json());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_words_give_as_before() {
    let (f, owner) = narrowed_fixture().await;
    for entries in [&["deploy"][..], &["deploy:sales"]] {
        let token = narrow_token(&f, &owner, entries).await;
        for role in ["viewer", "collaborator", "owner"] {
            let made = put_access(&f, &token, "private", &[("vwr", role)]).await;
            assert_eq!(
                made.status,
                StatusCode::OK,
                "{entries:?} {role}: {:?}",
                made.json()
            );
        }
        for visibility in ["all_users", "private", "public", "private"] {
            let made = put_access(&f, &token, visibility, &[]).await;
            // A Hub that serves no public content refuses `public` anyway.
            assert!(
                made.status == StatusCode::OK
                    || (visibility == "public" && made.error.as_deref() != Some("role.not_held")),
                "{entries:?} {visibility}: {:?}",
                made.json()
            );
        }
    }
    // `admin`, and a session of the same account.
    let admin = narrow_token(&f, &f.admin, &["admin"]).await;
    for (who, token) in [("by-token", &admin), ("by-session", &f.admin)] {
        for (i, role) in ["publisher", "admin", "account-manager"].iter().enumerate() {
            let name = format!("{who}-{i}");
            let made = create_account(&f, token, &name, role).await;
            assert_eq!(
                made.status,
                StatusCode::CREATED,
                "{name}: {:?}",
                made.json()
            );
        }
        let made = reset(&f, token, "pub-owner").await;
        assert_eq!(made.status, StatusCode::OK, "{who}: {:?}", made.json());
        let made = put_access(&f, token, "all_users", &[("vwr", "owner")]).await;
        assert_eq!(made.status, StatusCode::OK, "{who}: {:?}", made.json());
        let made = put_access(&f, token, "private", &[]).await;
        assert_eq!(made.status, StatusCode::OK, "{who}: {:?}", made.json());
    }
}
