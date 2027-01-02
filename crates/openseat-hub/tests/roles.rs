//! The roles design, AC5: administrators make, change and delete roles
//! through the API, and every member of a role decides by what it holds
//! (design `roles.md`, section 8 and the journeys of section "Critical User
//! Journeys").

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_hub::api::{self, Ctx, ErrorMark};
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_store::model::Group;
use openseat_store::repo::{GroupRepo, RoleRepo, SpaceRepo, UserRepo};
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_catalogue_and_the_roles_are_read_by_any_account() {
    let f = fixture().await;
    let (plain, _) = account(&f, "pub-plain", "publisher").await;
    let permissions = get(&f, "/api/v1/permissions", &plain).await;
    assert_eq!(permissions.outcome(), (200, None));
    let items = permissions.json()["items"].as_array().unwrap().clone();
    assert_eq!(items.len(), 46);
    assert_eq!(items[0]["name"], "space.open");
    assert_eq!(items[0]["kind"], "space");
    assert_eq!(items[0]["class"], "read");
    assert!(items[0]["description"].as_str().unwrap().len() > 3);

    let roles = get(&f, "/api/v1/roles", &plain).await;
    assert_eq!(roles.outcome(), (200, None));
    let items = roles.json()["items"].as_array().unwrap().clone();
    let names: Vec<(String, String)> = items
        .iter()
        .map(|r| {
            (
                r["kind"].as_str().unwrap().to_owned(),
                r["name"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            ("server", "admin"),
            ("server", "publisher"),
            ("server", "viewer"),
            ("space", "collaborator"),
            ("space", "owner"),
            ("space", "viewer"),
            ("galaxy", "admin"),
            ("galaxy", "member"),
            ("galaxy", "owner"),
            ("galaxy", "publisher"),
        ]
        .map(|(k, n)| (k.to_owned(), n.to_owned()))
    );
    assert!(items.iter().all(|r| r.get("holders").is_none()));
    let only_space = get(&f, "/api/v1/roles?kind=space", &plain).await.json();
    assert_eq!(only_space["items"].as_array().unwrap().len(), 3);

    let viewer = get(&f, "/api/v1/roles/space/viewer", &plain).await;
    assert_eq!(viewer.outcome(), (200, None));
    assert_eq!(
        viewer.json()["permissions"],
        serde_json::json!(["space.open", "space.runs.read"])
    );
    let admin = get(&f, "/api/v1/roles/server/admin", &plain).await.json();
    assert_eq!(admin["permissions"], serde_json::json!(["*"]));
    assert_eq!(admin["locked"], true);
    assert_eq!(admin["every_space"], "owner");

    // An administrator also sees who holds each role.
    let listed = get(&f, "/api/v1/roles", &f.admin).await.json();
    let publisher = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "server" && r["name"] == "publisher")
        .unwrap()
        .clone();
    assert_eq!(publisher["holders"]["users"], 1);
    assert_eq!(
        get(&f, "/api/v1/roles/space/nope", &f.admin)
            .await
            .outcome(),
        (404, Some("request.not_found"))
    );
    assert_eq!(
        get(&f, "/api/v1/roles/galaxy/viewer", &f.admin)
            .await
            .outcome(),
        (404, Some("request.not_found"))
    );
    // Only an administrator changes a role.
    let refused = call(
        &f,
        "POST",
        "/api/v1/roles",
        &plain,
        None,
        serde_json::json!({"kind": "space", "name": "x", "permissions": ["space.open"]}),
    )
    .await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cuj_r1_a_log_reader_reads_logs_and_nothing_more() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    // A publisher's reach is every space role; a viewer's is the space
    // `viewer`, which bounds every grant (AC-11).
    let (member, member_id) = account(&f, "pub-member", "publisher").await;
    let (capped, capped_id) = account(&f, "vwr", "viewer").await;
    let sales = make_space(&f, &owner, "sales").await;
    let made = call(
        &f,
        "POST",
        "/api/v1/roles",
        &f.admin,
        None,
        serde_json::json!({
            "kind": "space", "name": "log-reader",
            "permissions": ["space.logs.read", "space.deployments.read", "space.open"]
        }),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    let key = made.json()["key"].as_str().unwrap().to_owned();
    group_of(&f, "support", &[member_id, capped_id]).await;
    // The owner gives the role to the group by its name.
    let given = call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        Some(sales.revision),
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "group", "principal": "support", "role": "log-reader"}
        ]}),
    )
    .await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    assert_eq!(given.json()["rules"][0]["role"], "log-reader");
    let _ = key;

    assert_eq!(
        get(&f, "/api/v1/spaces/sales/deployments", &member)
            .await
            .outcome(),
        (200, None)
    );
    assert_ne!(
        get(&f, "/api/v1/spaces/sales/logs", &member)
            .await
            .status
            .as_u16(),
        403
    );
    let deploy = call(
        &f,
        "POST",
        "/api/v1/spaces/sales/deployments",
        &member,
        None,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(deploy.outcome(), (403, Some("auth.forbidden")));
    assert!(
        deploy.json()["message"]
            .as_str()
            .unwrap()
            .contains("space.deploy"),
        "{:?}",
        deploy.json()
    );
    assert_eq!(
        get(&f, "/api/v1/spaces/sales/secrets", &member)
            .await
            .outcome(),
        (403, Some("auth.forbidden"))
    );
    // A server viewer is capped at the space `viewer`: the role gives it
    // the space and no more.
    assert_eq!(
        get(&f, "/api/v1/spaces/sales/deployments", &capped)
            .await
            .outcome(),
        (403, Some("auth.forbidden"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_needs_the_revision_read() {
    let f = fixture().await;
    let made = call(
        &f,
        "POST",
        "/api/v1/roles",
        &f.admin,
        None,
        serde_json::json!({"kind": "space", "name": "log-reader", "permissions": ["space.open"]}),
    )
    .await;
    assert_eq!(made.outcome().0, 201);
    assert_eq!(made.json()["revision"], 1);
    let path = "/api/v1/roles/space/log-reader";
    let edited = call(
        &f,
        "PATCH",
        path,
        &f.admin,
        Some(1),
        serde_json::json!({"permissions": ["space.open", "space.logs.read"]}),
    )
    .await;
    assert_eq!(edited.outcome(), (200, None), "{:?}", edited.json());
    assert_eq!(edited.json()["revision"], 2);
    let again = call(
        &f,
        "PATCH",
        path,
        &f.admin,
        Some(1),
        serde_json::json!({"description": "late"}),
    )
    .await;
    assert_eq!(again.outcome(), (409, Some("conflict.revision")));
    // No `If-Match` is no edit.
    let bare = call(&f, "PATCH", path, &f.admin, None, serde_json::json!({})).await;
    assert_eq!(bare.outcome(), (400, Some("request.invalid")));
    // The new set is read back; a delete answers what it moved.
    let read = get(&f, path, &f.admin).await.json();
    assert_eq!(
        read["permissions"],
        serde_json::json!(["space.logs.read", "space.open"])
    );
    let gone = call(&f, "DELETE", path, &f.admin, None, serde_json::json!({})).await;
    assert_eq!(gone.outcome(), (200, None));
    assert_eq!(
        gone.json(),
        serde_json::json!({
            "users": 0, "groups": 0, "rules": 0, "revoked": [], "revoked_count": 0
        })
    );
    assert_eq!(
        get(&f, path, &f.admin).await.outcome(),
        (404, Some("request.not_found"))
    );
}

/// `GET /admin/rebuilds/{id}` leaves out a space its reader cannot open, as
/// the rebuild does when the reader names it (Note 21 of the plan).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_shows_a_reader_no_space_it_cannot_open() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    make_space(&f, &owner, "sales").await;
    let made = call(
        &f,
        "POST",
        "/api/v1/roles",
        &f.admin,
        None,
        serde_json::json!({
            "kind": "server", "name": "status-reader",
            "permissions": ["server.status.read"]
        }),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    let key = made.json()["key"].as_str().unwrap().to_owned();
    let (reader, reader_id) = account(&f, "status-reader", "viewer").await;
    let mut user = f.app.store.user(reader_id).await.unwrap().unwrap();
    user.role = openseat_store::model::ServerRole::parse(&key).unwrap();
    f.app.store.update_user(&user).await.unwrap();
    f.app.auth.cache().invalidate_user(reader_id);

    // The rebuild answers the spaces its reader may name: the check that
    // `GET /admin/rebuilds/{id}` applies to each space it lists.
    let space = f.app.store.space_by_name("sales").await.unwrap().unwrap();
    let app = Arc::clone(&f.app);
    let held = |user| {
        let app = Arc::clone(&app);
        async move {
            app.auth
                .user_permissions_now(user, Some(space.id))
                .await
                .unwrap()
                .and_then(|(_, in_space)| in_space)
                .unwrap_or(openseat_types::permissions::PermSet::EMPTY)
                .contains(openseat_types::permissions::Perm::SpaceOpen)
        }
    };
    assert!(
        !held(reader_id).await,
        "a reader with no reach opens no space"
    );
    let admin_id = f.app.store.user_by_name("admin").await.unwrap().unwrap().id;
    assert!(held(admin_id).await);
    let _ = reader;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_holds_a_server_role_named_in_its_body() {
    let f = fixture().await;
    let made = call(
        &f,
        "POST",
        "/api/v1/groups",
        &f.admin,
        None,
        serde_json::json!({"name": "support", "role": "publisher"}),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    assert_eq!(made.json()["role"], "publisher");
    // A body without `role` keeps it; `null` takes it away.
    let kept = call(
        &f,
        "PUT",
        "/api/v1/groups/support",
        &f.admin,
        made.json()["revision"].as_i64(),
        serde_json::json!({"name": "support", "members": []}),
    )
    .await;
    assert_eq!(kept.outcome(), (200, None), "{:?}", kept.json());
    assert_eq!(kept.json()["role"], "publisher");
    let cleared = call(
        &f,
        "PUT",
        "/api/v1/groups/support",
        &f.admin,
        kept.json()["revision"].as_i64(),
        serde_json::json!({"name": "support", "members": [], "role": null}),
    )
    .await;
    assert_eq!(cleared.outcome(), (200, None), "{:?}", cleared.json());
    assert!(cleared.json().get("role").is_none(), "{:?}", cleared.json());
    // A role that is no server role is refused and changes nothing.
    let refused = call(
        &f,
        "PUT",
        "/api/v1/groups/support",
        &f.admin,
        cleared.json()["revision"].as_i64(),
        serde_json::json!({"name": "support", "members": [], "role": "nobody"}),
    )
    .await;
    assert_eq!(
        refused.outcome(),
        (400, Some("role.not_found")),
        "{:?}",
        refused.json()
    );
    // `admin` is refused while groups may not hold it.
    let refused = call(
        &f,
        "PUT",
        "/api/v1/groups/support",
        &f.admin,
        cleared.json()["revision"].as_i64(),
        serde_json::json!({"name": "support", "members": [], "role": "admin"}),
    )
    .await;
    assert_eq!(
        refused.outcome().1,
        Some("role.invalid"),
        "{:?}",
        refused.json()
    );
    // The refusals changed nothing: the group is as the clearing left it.
    let after = get(&f, "/api/v1/groups/support", &f.admin).await.json();
    assert!(after.get("role").is_none(), "{after}");
    assert_eq!(after["revision"], cleared.json()["revision"]);
    assert!(
        f.app
            .store
            .group_server_roles()
            .await
            .unwrap()
            .into_iter()
            .all(|(id, _)| id.to_string() != after["id"].as_str().unwrap()),
        "the store holds no role for the group"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_that_is_made_with_a_refused_role_is_not_made() {
    let f = fixture().await;
    for role in ["nobody", "admin"] {
        let made = call(
            &f,
            "POST",
            "/api/v1/groups",
            &f.admin,
            None,
            serde_json::json!({"name": "support", "role": role}),
        )
        .await;
        assert_eq!(made.status.as_u16() / 100, 4, "{role}: {:?}", made.json());
        let seen = get(&f, "/api/v1/groups/support", &f.admin).await;
        assert_eq!(seen.outcome(), (404, Some("request.not_found")), "{role}");
        assert!(
            f.app
                .store
                .group_by_name("support")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_put_whose_member_change_is_refused_leaves_the_role_as_it_was() {
    let f = fixture().await;
    let (_, member) = account(&f, "ci-user", "publisher").await;
    // A group of a provider: its name and members are the provider's.
    let group = Group {
        id: GroupId::new(),
        created_at: 0,
        updated_at: 0,
        revision: 1,
        name: "corp-ops".to_owned(),
        source: "corp".to_owned(),
    };
    f.app.store.insert_group(&group).await.unwrap();
    f.app
        .store
        .add_group_member(group.id, member, 0)
        .await
        .unwrap();
    f.app.auth.cache().invalidate_groups();
    let before = get(&f, "/api/v1/groups/corp-ops", &f.admin).await.json();
    // A change of members and of role in one body is refused whole.
    let refused = call(
        &f,
        "PUT",
        "/api/v1/groups/corp-ops",
        &f.admin,
        before["revision"].as_i64(),
        serde_json::json!({"name": "corp-ops", "members": [], "role": "publisher"}),
    )
    .await;
    assert_eq!(
        refused.outcome(),
        (400, Some("request.invalid")),
        "{:?}",
        refused.json()
    );
    let after = get(&f, "/api/v1/groups/corp-ops", &f.admin).await.json();
    assert!(after.get("role").is_none(), "{after}");
    assert_eq!(after["revision"], before["revision"]);
    assert_eq!(after["members"], serde_json::json!(["ci-user"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_put_that_changes_nothing_is_refused_on_a_stale_revision() {
    let f = fixture().await;
    let made = call(
        &f,
        "POST",
        "/api/v1/groups",
        &f.admin,
        None,
        serde_json::json!({"name": "support", "members": []}),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    let revision = made.json()["revision"].as_i64().unwrap();
    let stale = call(
        &f,
        "PUT",
        "/api/v1/groups/support",
        &f.admin,
        Some(revision + 3),
        serde_json::json!({"name": "support", "members": []}),
    )
    .await;
    assert_eq!(
        stale.outcome(),
        (409, Some("conflict.revision")),
        "{:?}",
        stale.json()
    );
}

/// The galaxy roles come last: a program that knows two kinds and takes the
/// first `admin` finds the server's, as it always did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_galaxy_roles_are_listed_after_the_others() {
    let f = fixture().await;
    let stored = f.app.store.list_roles().await.unwrap();
    let kind = openseat_types::permissions::RoleKind::Galaxy;
    assert_eq!(stored.iter().filter(|r| r.kind == kind).count(), 4);
    let listed = get(&f, "/api/v1/roles", &f.admin).await.json();
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 10, "{listed}");
    let first = items.iter().position(|r| r["kind"] == "galaxy");
    assert_eq!(first, Some(6), "{listed}");
    let asked = get(&f, "/api/v1/roles?kind=galaxy", &f.admin).await;
    assert_eq!(asked.outcome(), (200, None));
    assert_eq!(asked.json()["items"].as_array().unwrap(), &items[6..]);
}

/// A rule bound to a galaxy ends by the name of an account that is there, and
/// only a galaxy role takes a `space_role`. Each is refused by name, not
/// passed over, and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_belongs_to_galaxies_is_refused_and_writes_nothing() {
    let f = fixture().await;
    let (owner, _) = account(&f, "owner", "publisher").await;
    let space = make_space(&f, &owner, "sales").await;
    let path = "/api/v1/spaces/sales/access";
    let mut body = serde_json::json!({
        "visibility": "all_users",
        "rules": [],
        "end_bound": [
            {"principal_kind": "user", "principal": "nobody"}
        ],
    });
    let refused = call(&f, "PUT", path, &owner, Some(space.revision), body.clone()).await;
    assert_eq!(
        refused.outcome(),
        (400, Some("request.invalid")),
        "{:?}",
        refused.json()
    );
    assert!(
        refused.json()["message"]
            .as_str()
            .unwrap()
            .contains("There is no user `nobody`"),
        "{:?}",
        refused.json()
    );
    // `null` is no list.
    body["end_bound"] = serde_json::Value::Null;
    let null = call(&f, "PUT", path, &owner, Some(space.revision), body.clone()).await;
    assert!(null.status.is_client_error(), "{:?}", null.json());
    let row = f.app.store.space_by_name("sales").await.unwrap().unwrap();
    assert_eq!(row.revision, space.revision);
    // An empty list ends nothing, nor does an account that has no such rule:
    // the space is personal.
    let user = serde_json::json!([{"principal_kind": "user", "principal": "owner"}]);
    for ends in [serde_json::json!([]), user] {
        let row = f.app.store.space_by_name("sales").await.unwrap().unwrap();
        body["end_bound"] = ends;
        let taken = call(&f, "PUT", path, &owner, Some(row.revision), body.clone()).await;
        assert_eq!(taken.outcome(), (200, None), "{:?}", taken.json());
    }

    let mut role = serde_json::json!({
        "kind": "space", "name": "opener", "permissions": ["space.open"],
        "space_role": "viewer",
    });
    let refused = call(&f, "POST", "/api/v1/roles", &f.admin, None, role.clone()).await;
    assert_eq!(
        refused.outcome(),
        (400, Some("role.invalid")),
        "{:?}",
        refused.json()
    );
    let one = "/api/v1/roles/space/opener";
    assert_eq!(get(&f, one, &f.admin).await.outcome().0, 404);
    // `null` is the same as leaving it out of a new role.
    role["space_role"] = serde_json::Value::Null;
    let made = call(&f, "POST", "/api/v1/roles", &f.admin, None, role).await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    let revision = made.json()["revision"].as_i64();
    // In a change `null` clears it, which only a galaxy role could do.
    for given in [serde_json::json!("viewer"), serde_json::Value::Null] {
        let change = serde_json::json!({"description": "x", "space_role": given});
        let refused = call(&f, "PATCH", one, &f.admin, revision, change).await;
        assert_eq!(
            refused.outcome(),
            (400, Some("role.invalid")),
            "{given}: {:?}",
            refused.json()
        );
    }
    let after = get(&f, one, &f.admin).await.json();
    assert_eq!(after["revision"].as_i64(), revision);
    assert_eq!(after["description"], "");
}

/// `PUT /access` compares `If-Match` with the space it reads before any
/// check of the body: a revision ahead is a conflict, whatever the body.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_put_of_access_on_a_revision_ahead_is_a_conflict_before_any_check() {
    let f = fixture().await;
    let (owner, _) = account(&f, "owner", "publisher").await;
    let space = make_space(&f, &owner, "sales").await;
    let body = serde_json::json!({
        "visibility": "private",
        "rules": [{"principal_kind": "user", "principal": "nobody", "role": "viewer"}],
    });
    let path = "/api/v1/spaces/sales/access";
    let ahead = call(
        &f,
        "PUT",
        path,
        &owner,
        Some(space.revision + 1),
        body.clone(),
    )
    .await;
    assert_eq!(
        ahead.outcome(),
        (409, Some("conflict.revision")),
        "{:?}",
        ahead.json()
    );
    // At the revision read, the body is what is refused.
    let read = call(&f, "PUT", path, &owner, Some(space.revision), body).await;
    assert_ne!(read.outcome(), (409, Some("conflict.revision")));
    assert!(read.status.is_client_error(), "{:?}", read.json());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_group_is_given_a_role_by_the_route() {
    let f = fixture().await;
    let (_, member) = account(&f, "ci-user", "publisher").await;
    let group = Group {
        id: GroupId::new(),
        created_at: 0,
        updated_at: 0,
        revision: 1,
        name: "corp-ops".to_owned(),
        source: "corp".to_owned(),
    };
    f.app.store.insert_group(&group).await.unwrap();
    f.app
        .store
        .add_group_member(group.id, member, 0)
        .await
        .unwrap();
    f.app.auth.cache().invalidate_groups();
    let before = get(&f, "/api/v1/groups/corp-ops", &f.admin).await.json();
    // The body is the group as read, with the role: nothing else changes.
    let given = call(
        &f,
        "PUT",
        "/api/v1/groups/corp-ops",
        &f.admin,
        before["revision"].as_i64(),
        serde_json::json!({"name": "corp-ops", "members": ["ci-user"], "role": "publisher"}),
    )
    .await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    assert_eq!(given.json()["role"], "publisher");
    assert_eq!(given.json()["members"], serde_json::json!(["ci-user"]));
    let after = get(&f, "/api/v1/groups/corp-ops", &f.admin).await.json();
    assert_eq!(after["role"], "publisher");
    // And taken away again, the same way.
    let cleared = call(
        &f,
        "PUT",
        "/api/v1/groups/corp-ops",
        &f.admin,
        after["revision"].as_i64(),
        serde_json::json!({"name": "corp-ops", "members": ["ci-user"], "role": null}),
    )
    .await;
    assert_eq!(cleared.outcome(), (200, None), "{:?}", cleared.json());
    assert!(cleared.json().get("role").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_lists_admin_by_a_group_only_while_groups_may_hold_it() {
    use openseat_store::repo::RoleRepo;
    use openseat_types::permissions::RoleKind;
    let f = fixture().await;
    let (_, alice) = account(&f, "alice", "viewer").await;
    let group = group_of(&f, "ops", &[alice]).await;
    // A group that holds `admin` in the rows while the configuration does
    // not let groups hold it (as after the key was turned off).
    let admin_row = f
        .app
        .store
        .role(RoleKind::Server, "admin")
        .await
        .unwrap()
        .unwrap();
    f.app
        .store
        .set_group_server_role(
            group.id,
            group.revision,
            Some(("admin", admin_row.revision)),
            0,
        )
        .await
        .unwrap();
    f.app
        .auth
        .roles_changed(f.app.store.access_revision().await.unwrap())
        .await
        .unwrap();
    let seen = get(&f, "/api/v1/users/alice", &f.admin).await;
    assert_eq!(seen.outcome(), (200, None), "{:?}", seen.json());
    let roles = seen.json()["roles"].clone();
    let names: Vec<&str> = roles
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["viewer"], "{roles}");
}

async fn create_space_status(f: &Fixture, token: &str, name: &str) -> (u16, Option<String>) {
    let made = send(
        f,
        "POST",
        "/api/v1/spaces",
        token,
        serde_json::json!({"name": name, "type": "fastapi"}).to_string(),
    )
    .await;
    (made.status.as_u16(), made.error.clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cuj_r2_publishers_from_a_group() {
    let f = fixture().await;
    let (vwr, _) = account(&f, "vwr", "viewer").await;
    assert_eq!(create_space_status(&f, &vwr, "first").await.0, 403);
    let made = call(
        &f,
        "POST",
        "/api/v1/groups",
        &f.admin,
        None,
        serde_json::json!({"name": "publishers", "members": ["vwr"], "role": "publisher"}),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    assert_eq!(create_space_status(&f, &vwr, "first").await.0, 201);
    let user = get(&f, "/api/v1/users/vwr", &f.admin).await.json();
    assert_eq!(user["role"], "viewer");
    assert_eq!(
        user["roles"],
        serde_json::json!([
            {"name": "viewer", "via": "direct"},
            {"name": "publisher", "via": "group:publishers"}
        ])
    );
    // Without `role` the group keeps it; `null` takes it away.
    let kept = call(
        &f,
        "PUT",
        "/api/v1/groups/publishers",
        &f.admin,
        made.json()["revision"].as_i64(),
        serde_json::json!({"name": "publishers", "members": ["vwr"]}),
    )
    .await;
    assert_eq!(kept.json()["role"], "publisher", "{:?}", kept.json());
    assert_eq!(create_space_status(&f, &vwr, "second").await.0, 201);
    let cleared = call(
        &f,
        "PUT",
        "/api/v1/groups/publishers",
        &f.admin,
        kept.json()["revision"].as_i64(),
        serde_json::json!({"name": "publishers", "members": ["vwr"], "role": null}),
    )
    .await;
    assert_eq!(cleared.outcome(), (200, None), "{:?}", cleared.json());
    assert_eq!(create_space_status(&f, &vwr, "third").await.0, 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cuj_r4_an_edited_role_applies_at_once_and_lists_its_reach() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (member, member_id) = account(&f, "pub-member", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    group_of(&f, "ci", &[member_id]).await;
    let role = call(
        &f,
        "POST",
        "/api/v1/roles",
        &f.admin,
        None,
        serde_json::json!({
            "kind": "space", "name": "deployer",
            "permissions": ["space.deploy", "space.open"]
        }),
    )
    .await;
    assert_eq!(role.outcome(), (201, None), "{:?}", role.json());
    let given = call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        Some(sales.revision),
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "group", "principal": "ci", "role": "deployer"}
        ]}),
    )
    .await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    let put = |token: String| {
        let f = &f;
        async move {
            call(
                f,
                "PUT",
                "/api/v1/spaces/sales/secrets/token",
                &token,
                None,
                serde_json::json!({"value": "v"}),
            )
            .await
        }
    };
    assert_eq!(
        put(member.clone()).await.outcome(),
        (403, Some("auth.forbidden"))
    );
    let edited = call(
        &f,
        "PATCH",
        "/api/v1/roles/space/deployer",
        &f.admin,
        role.json()["revision"].as_i64(),
        serde_json::json!({"permissions": ["space.deploy", "space.open", "space.secrets.edit"]}),
    )
    .await;
    assert_eq!(edited.outcome(), (200, None), "{:?}", edited.json());
    assert_ne!(put(member).await.status.as_u16(), 403);
    // The edit is in the event log with the holders' counts.
    use openseat_store::repo::EventRepo;
    let events = f.app.store.list_events(None, None, 100).await.unwrap();
    let event = events
        .iter()
        .find(|e| e.kind == "role.updated")
        .expect("role.updated");
    assert!(
        event.detail.to_string().contains("groups"),
        "{:?}",
        event.detail
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn my_permissions_and_my_role_answer_as_the_design_says() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (member, member_id) = account(&f, "pub-member", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    group_of(&f, "ci", &[member_id]).await;
    call(
        &f,
        "POST",
        "/api/v1/roles",
        &f.admin,
        None,
        serde_json::json!({
            "kind": "space", "name": "deployer",
            "permissions": ["space.deploy", "space.open"]
        }),
    )
    .await;
    call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        Some(sales.revision),
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "group", "principal": "ci", "role": "deployer"}
        ]}),
    )
    .await;
    let listed = |token: String| {
        let f = &f;
        async move {
            let page = get(f, "/api/v1/spaces", &token).await.json();
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["name"] == "sales")
                .cloned()
                .expect("sales is listed")
        }
    };
    let mine = listed(owner).await;
    assert_eq!(mine["my_role"], "owner");
    assert!(
        mine["my_permissions"].as_array().unwrap().len() >= 16,
        "{mine}"
    );
    let theirs = listed(member).await;
    assert_eq!(
        theirs["my_permissions"],
        serde_json::json!(["space.deploy", "space.open"])
    );
    // A space open to all users, with no grant: the visitor's permissions.
    let open = make_space(&f, &f.admin, "open-one").await;
    let opened = call(
        &f,
        "PUT",
        "/api/v1/spaces/open-one/access",
        &f.admin,
        Some(open.revision),
        serde_json::json!({"visibility": "all_users", "rules": []}),
    )
    .await;
    assert_eq!(opened.outcome(), (200, None), "{:?}", opened.json());
    let (plain, _) = account(&f, "pub-plain", "viewer").await;
    let page = get(&f, "/api/v1/spaces", &plain).await.json();
    let seen = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "open-one")
        .cloned()
        .expect("a space open to all users is listed for a viewer");
    assert!(seen.get("my_role").is_none(), "{seen}");
    assert_eq!(
        seen["my_permissions"],
        serde_json::json!(["space.open", "space.runs.read"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_that_does_not_exist_is_refused_in_a_body_and_old_bodies_work() {
    let f = fixture().await;
    for role in ["unknown", "nobody", "Publisher"] {
        let made = call(
            &f,
            "POST",
            "/api/v1/users",
            &f.admin,
            None,
            serde_json::json!({"name": "dana", "role": role}),
        )
        .await;
        assert_eq!(
            made.outcome(),
            (400, Some("role.not_found")),
            "{role}: {:?}",
            made.json()
        );
    }
    assert!(f.app.store.user_by_name("dana").await.unwrap().is_none());
    // The seeded words work as before, and a server role of the same name as
    // no space role does not name a space role.
    let made = call(
        &f,
        "POST",
        "/api/v1/users",
        &f.admin,
        None,
        serde_json::json!({"name": "dana", "role": "publisher"}),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    assert_eq!(made.json()["role"], "publisher");
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    let refused = call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        Some(sales.revision),
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": "dana", "role": "publisher"}
        ]}),
    )
    .await;
    assert_eq!(
        refused.outcome(),
        (400, Some("role.not_found")),
        "{:?}",
        refused.json()
    );
}

/// The consent page names as controllers the rules whose role holds
/// `space.deploy`, whatever the role is called (Note 21 of the plan).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_consent_page_names_the_holders_of_deploy_by_the_permission() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (_, member_id) = account(&f, "pub-member", "publisher").await;
    let (_, reader_id) = account(&f, "pub-reader", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    group_of(&f, "ci", &[member_id]).await;
    group_of(&f, "auditors", &[reader_id]).await;
    for (name, perms) in [
        (
            "deployer",
            serde_json::json!(["space.deploy", "space.open"]),
        ),
        (
            "log-reader",
            serde_json::json!(["space.logs.read", "space.open"]),
        ),
    ] {
        let made = call(
            &f,
            "POST",
            "/api/v1/roles",
            &f.admin,
            None,
            serde_json::json!({"kind": "space", "name": name, "permissions": perms}),
        )
        .await;
        assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    }
    let given = call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        Some(sales.revision),
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "group", "principal": "ci", "role": "deployer"},
            {"principal_kind": "group", "principal": "auditors", "role": "log-reader"}
        ]}),
    )
    .await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    let space = f.app.store.space_by_name("sales").await.unwrap().unwrap();
    let sentence = openseat_hub::web::consent::controlled_sentence(&f.app, &space)
        .await
        .unwrap();
    assert!(sentence.contains("<strong>ci</strong>"), "{sentence}");
    assert!(!sentence.contains("auditors"), "{sentence}");
    assert!(sentence.contains("pub-owner"), "{sentence}");
}

// ------------------------------------- tokens that follow a role (AC6) ----

/// A custom role, and the body of the answer that made it.
async fn custom_role(f: &Fixture, body: serde_json::Value) -> serde_json::Value {
    let made = call(f, "POST", "/api/v1/roles", &f.admin, None, body).await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    made.json()
}

async fn log_reader(f: &Fixture) -> serde_json::Value {
    custom_role(
        f,
        serde_json::json!({
            "kind": "space", "name": "log-reader",
            "permissions": ["space.logs.read", "space.open"]
        }),
    )
    .await
}

/// A token made by `maker` with these entries: its value and its id.
async fn entry_token(f: &Fixture, maker: &str, entries: &[&str]) -> (String, String) {
    let made = call(
        f,
        "POST",
        "/api/v1/tokens",
        maker,
        None,
        serde_json::json!({"label": "ci", "scopes": entries}),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json());
    let body = made.json();
    (
        body["value"].as_str().unwrap().to_owned(),
        body["id"].as_str().unwrap().to_owned(),
    )
}

/// The events of one kind, the newest first, once there are `wanted` of
/// them.
async fn events_of(f: &Fixture, kind: &str, wanted: usize) -> Vec<openseat_types::event::Event> {
    use openseat_store::repo::EventRepo;
    let mut found = Vec::new();
    for _ in 0..30 {
        let events = f.app.store.list_events(None, None, 500).await.unwrap();
        found = events.into_iter().filter(|e| e.kind == kind).collect();
        if found.len() >= wanted {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    found
}

/// `PUT /groups/{name}` with the revision the group has now.
async fn put_group(f: &Fixture, name: &str, body: serde_json::Value) -> Answer {
    let path = format!("/api/v1/groups/{name}");
    let read = get(f, &path, &f.admin).await;
    assert_eq!(read.outcome(), (200, None), "{:?}", read.json());
    let revision = read.json()["revision"].as_i64();
    let answer = call(f, "PUT", &path, &f.admin, revision, body).await;
    assert_eq!(answer.outcome(), (200, None), "{:?}", answer.json());
    answer
}

/// Leaving a group takes its role away here with the write: no wait, no
/// new sign-in and no new token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_a_group_takes_its_role_away_at_once() {
    let f = fixture().await;
    let (vwr, _) = account(&f, "vwr", "viewer").await;
    let made = call(
        &f,
        "POST",
        "/api/v1/groups",
        &f.admin,
        None,
        serde_json::json!({"name": "publishers", "members": ["vwr"], "role": "publisher"}),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    assert_eq!(create_space_status(&f, &vwr, "first").await, (201, None));

    // The body has no `role`: the group keeps its role and the member goes.
    let left = put_group(
        &f,
        "publishers",
        serde_json::json!({"name": "publishers", "members": []}),
    )
    .await;
    assert_eq!(left.json()["role"], "publisher");
    assert_eq!(
        create_space_status(&f, &vwr, "second").await,
        (403, Some("auth.forbidden".to_owned()))
    );
    let user = get(&f, "/api/v1/users/vwr", &f.admin).await.json();
    assert_eq!(
        user["roles"],
        serde_json::json!([{"name": "viewer", "via": "direct"}])
    );
}

/// Section 10 of the design: the events of a group's role, of an account
/// and of a space's access carry the key of a role and its name. A custom
/// role's key is a UUID, which says nothing to a reader of the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_events_name_a_role_beside_its_key() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (_, alice) = account(&f, "alice", "viewer").await;
    let sales = make_space(&f, &owner, "sales").await;
    let ops = custom_role(
        &f,
        serde_json::json!({
            "kind": "server", "name": "ops", "permissions": ["server.status.read"]
        }),
    )
    .await;
    let reader = log_reader(&f).await;

    // A group is given a role, another one, and none.
    let made = call(
        &f,
        "POST",
        "/api/v1/groups",
        &f.admin,
        None,
        serde_json::json!({"name": "support"}),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    for role in [
        serde_json::json!("ops"),
        serde_json::json!("publisher"),
        serde_json::Value::Null,
    ] {
        put_group(
            &f,
            "support",
            serde_json::json!({"name": "support", "members": [], "role": role}),
        )
        .await;
    }
    let none = serde_json::json!({"key": null, "name": null});
    let custom = serde_json::json!({"key": ops["key"], "name": "ops"});
    let publisher = serde_json::json!({"key": "publisher", "name": "publisher"});
    let details: Vec<_> = events_of(&f, "group.role_changed", 3)
        .await
        .into_iter()
        .rev()
        .map(|e| e.detail)
        .collect();
    assert_eq!(
        details,
        [
            serde_json::json!({"group": "support", "role_old": none, "role_new": custom}),
            serde_json::json!({"group": "support", "role_old": custom, "role_new": publisher}),
            serde_json::json!({"group": "support", "role_old": publisher, "role_new": none}),
        ]
    );

    // An account is given a role.
    let read = get(&f, "/api/v1/users/alice", &f.admin).await.json();
    let given = call(
        &f,
        "PATCH",
        "/api/v1/users/alice",
        &f.admin,
        read["revision"].as_i64(),
        serde_json::json!({"role": "ops"}),
    )
    .await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    let updated = events_of(&f, "user.updated", 1).await;
    assert_eq!(updated.len(), 1, "{updated:?}");
    assert_eq!(
        updated[0].detail,
        serde_json::json!({
            "user": "alice", "role": ops["key"], "role_name": "ops",
            "disabled": false, "email_changed": false
        })
    );
    // A role that comes with the Hub: its key is its name.
    let given = call(
        &f,
        "PATCH",
        "/api/v1/users/alice",
        &f.admin,
        given.json()["revision"].as_i64(),
        serde_json::json!({"role": "publisher"}),
    )
    .await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    let updated = events_of(&f, "user.updated", 2).await;
    assert_eq!(updated.len(), 2, "{updated:?}");
    assert_eq!(updated[0].detail["role"], "publisher");
    assert_eq!(updated[0].detail["role_name"], "publisher");

    // A space is shared, with an account and with a group.
    let group = f
        .app
        .store
        .group_by_name("support")
        .await
        .unwrap()
        .unwrap()
        .id;
    let given = call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        Some(sales.revision),
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": "alice", "role": "log-reader"},
            {"principal_kind": "group", "principal": "support", "role": "log-reader"}
        ]}),
    )
    .await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    let changed = events_of(&f, "access.changed", 1).await;
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert_eq!(changed[0].space_id, Some(sales.id));
    assert_eq!(
        changed[0].detail,
        serde_json::json!({"visibility": "private", "rules": [
            {"user_id": alice.to_string(), "role": reader["key"], "role_name": "log-reader"},
            {"group_id": group.to_string(), "role": reader["key"], "role_name": "log-reader"}
        ]})
    );
    let given = call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        given.json()["revision"].as_i64(),
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": "alice", "role": "viewer"}
        ]}),
    )
    .await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    let changed = events_of(&f, "access.changed", 2).await;
    assert_eq!(changed.len(), 2, "{changed:?}");
    assert_eq!(
        changed[0].detail["rules"],
        serde_json::json!([
            {"user_id": alice.to_string(), "role": "viewer", "role_name": "viewer"}
        ])
    );
}

/// `role.deleted` names the role that is gone and the one that took its
/// place, and says what moved and which tokens were revoked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_event_of_a_deleted_role_names_it_and_its_replacement() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    account(&f, "alice", "viewer").await;
    let sales = make_space(&f, &owner, "sales").await;
    let reader = log_reader(&f).await;
    let given = call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        Some(sales.revision),
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": "alice", "role": "log-reader"}
        ]}),
    )
    .await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    let (_, token) = entry_token(&f, &owner, &["space-role:log-reader:sales"]).await;
    let path = "/api/v1/roles/space/log-reader";
    let held = send(&f, "DELETE", path, &f.admin, Body::empty()).await;
    assert_eq!(held.outcome(), (409, Some("role.in_use")));
    let path = "/api/v1/roles/space/log-reader?replace_with=viewer";
    let gone = send(&f, "DELETE", path, &f.admin, Body::empty()).await;
    assert_eq!(gone.outcome(), (200, None), "{:?}", gone.json());

    let events = events_of(&f, "role.deleted", 1).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0].detail,
        serde_json::json!({
            "kind": "space", "key": reader["key"], "name": "log-reader",
            "replacement": "viewer",
            "moved": {"users": 0, "groups": 0, "rules": 1},
            "tokens": {"count": 1, "ids": [token]}
        })
    );
}

/// The ids the owner's `GET /tokens` lists.
async fn listed_tokens(f: &Fixture, token: &str) -> Vec<String> {
    let listed = get(f, "/api/v1/tokens", token).await;
    assert_eq!(listed.outcome(), (200, None), "{:?}", listed.json());
    listed.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Which accounts hold which tokens is for who manages tokens: a delete
/// tells anyone else only how many it revoked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_names_revoked_tokens_only_to_who_manages_tokens() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    make_space(&f, &owner, "sales").await;
    log_reader(&f).await;
    entry_token(&f, &owner, &["space-role:log-reader:sales"]).await;
    let (roles, _) = entry_token(&f, &f.admin, &["server.roles.manage"]).await;
    let path = "/api/v1/roles/space/log-reader";
    let deleted = call(&f, "DELETE", path, &roles, None, serde_json::json!({})).await;
    assert_eq!(deleted.outcome(), (200, None), "{:?}", deleted.json());
    assert_eq!(deleted.json()["revoked_count"], 1);
    assert_eq!(deleted.json()["revoked"], serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_entry_follows_the_role_and_is_revoked_with_it() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    make_space(&f, &owner, "sales").await;
    let role = log_reader(&f).await;
    let key = role["key"].as_str().unwrap().to_owned();
    let (token, id) = entry_token(&f, &owner, &["space-role:log-reader:sales"]).await;

    let logs = "/api/v1/spaces/sales/logs";
    let runs = "/api/v1/spaces/sales/runs";
    assert_ne!(get(&f, logs, &token).await.status.as_u16(), 403);
    let refused = call(&f, "POST", runs, &token, None, serde_json::json!({})).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));

    let edited = call(
        &f,
        "PATCH",
        "/api/v1/roles/space/log-reader",
        &f.admin,
        role["revision"].as_i64(),
        serde_json::json!({"permissions": [
            "space.logs.read", "space.open", "space.runs.start"
        ]}),
    )
    .await;
    assert_eq!(edited.outcome(), (200, None), "{:?}", edited.json());
    let started = call(&f, "POST", runs, &token, None, serde_json::json!({})).await;
    assert_ne!(started.status.as_u16(), 403, "{:?}", started.json());
    let updated = events_of(&f, "role.updated", 1).await;
    assert_eq!(updated[0].detail["tokens"]["count"], 1);
    assert_eq!(updated[0].detail["tokens"]["ids"], serde_json::json!([id]));

    let renamed = call(
        &f,
        "PATCH",
        "/api/v1/roles/space/log-reader",
        &f.admin,
        edited.json()["revision"].as_i64(),
        serde_json::json!({"name": "log-viewer"}),
    )
    .await;
    assert_eq!(renamed.outcome(), (200, None), "{:?}", renamed.json());
    assert_ne!(get(&f, logs, &token).await.status.as_u16(), 403);
    assert!(f.app.auth.authenticate_bearer(&token, None).await.is_ok());

    let deleted = call(
        &f,
        "DELETE",
        "/api/v1/roles/space/log-viewer",
        &f.admin,
        None,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(deleted.outcome(), (200, None), "{:?}", deleted.json());
    assert_eq!(deleted.json()["revoked_count"], 1);
    assert_eq!(
        deleted.json()["revoked"],
        serde_json::json!([{"id": id, "user": "pub-owner", "label": "ci"}])
    );
    // At once, on a route and where the proxy asks.
    assert_eq!(get(&f, logs, &token).await.status.as_u16(), 401);
    assert!(f.app.auth.authenticate_bearer(&token, None).await.is_err());
    assert!(!listed_tokens(&f, &owner).await.contains(&id));

    let revoked = events_of(&f, "token.revoked", 1).await;
    assert_eq!(revoked[0].detail["reason"], "role_deleted", "{revoked:?}");
    assert_eq!(revoked[0].detail["role"], key.as_str());
    assert_eq!(revoked[0].detail["token"], id.as_str());
    let gone = events_of(&f, "role.deleted", 1).await;
    assert_eq!(gone[0].detail["tokens"]["count"], 1);
    assert_eq!(gone[0].detail["tokens"]["ids"], serde_json::json!([id]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_with_other_entries_is_revoked_whole() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    make_space(&f, &owner, "sales").await;
    log_reader(&f).await;
    let (token, _) = entry_token(&f, &owner, &["read", "space-role:log-reader"]).await;
    assert_eq!(
        get(&f, "/api/v1/spaces/sales", &token).await.outcome(),
        (200, None)
    );
    let path = "/api/v1/roles/space/log-reader";
    let deleted = send(&f, "DELETE", path, &f.admin, Body::empty()).await;
    assert_eq!(deleted.outcome(), (200, None), "{:?}", deleted.json());
    assert_eq!(
        get(&f, "/api/v1/spaces/sales", &token)
            .await
            .status
            .as_u16(),
        401
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_does_not_keep_a_role_in_use() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    make_space(&f, &owner, "sales").await;
    log_reader(&f).await;
    entry_token(&f, &owner, &["space-role:log-reader:sales"]).await;
    let path = "/api/v1/roles/space/log-reader";
    let held = get(&f, path, &f.admin).await.json()["holders"].clone();
    assert_eq!(
        held,
        serde_json::json!({"users": 0, "groups": 0, "rules": 0, "spaces": 0, "tokens": 1})
    );
    let deleted = send(&f, "DELETE", path, &f.admin, Body::empty()).await;
    assert_eq!(deleted.outcome(), (200, None), "{:?}", deleted.json());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_sees_the_tokens_of_a_role() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (vwr, _) = account(&f, "vwr", "viewer").await;
    custom_role(
        &f,
        serde_json::json!({
            "kind": "server", "name": "account-manager",
            "permissions": ["server.users.read", "server.users.manage"],
            "reach": "*"
        }),
    )
    .await;
    // A server permission is used with the `admin` scope.
    let made = call(
        &f,
        "POST",
        "/api/v1/users",
        &f.admin,
        None,
        serde_json::json!({"name": "mgr", "role": "account-manager"}),
    )
    .await;
    assert_eq!(made.outcome(), (201, None), "{:?}", made.json());
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    let mgr = token_for(&f.app, "mgr", &otp, true).await;
    make_space(&f, &owner, "sales").await;
    log_reader(&f).await;
    let entries = ["space-role:log-reader:sales"];
    let (_, first) = entry_token(&f, &owner, &entries).await;
    let (_, second) = entry_token(&f, &owner, &entries).await;
    let path = "/api/v1/roles/space/log-reader";

    let seen = get(&f, path, &f.admin).await.json();
    assert_eq!(seen["holders"]["tokens"], 2);
    let followers = serde_json::json!([
        {"id": first, "user": "pub-owner", "label": "ci"},
        {"id": second, "user": "pub-owner", "label": "ci"},
    ]);
    assert_eq!(seen["followers"], followers);
    let listed = get(&f, "/api/v1/roles?kind=space", &f.admin).await.json();
    let row = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "log-reader")
        .unwrap();
    assert_eq!(row["holders"]["tokens"], 2);
    assert!(row["followers"].is_null());

    let (narrow, _) = entry_token(&f, &f.admin, &["account.read", "server.users.read"]).await;
    for token in [&mgr, &narrow] {
        let seen = get(&f, path, token).await.json();
        assert_eq!(seen["holders"]["tokens"], 2, "{seen}");
        assert!(seen["followers"].is_null(), "{seen}");
    }
    let seen = get(&f, path, &vwr).await.json();
    assert!(seen["holders"].is_null(), "{seen}");
    assert!(seen["followers"].is_null(), "{seen}");

    // Each list holds at most 100; the counts are whole.
    for _ in 2..101 {
        entry_token(&f, &owner, &entries).await;
    }
    let seen = get(&f, path, &f.admin).await.json();
    assert_eq!(seen["holders"]["tokens"], 101);
    assert_eq!(seen["followers"].as_array().unwrap().len(), 100);
    let deleted = send(&f, "DELETE", path, &f.admin, Body::empty()).await;
    assert_eq!(deleted.outcome(), (200, None), "{:?}", deleted.json());
    assert_eq!(deleted.json()["revoked_count"], 101);
    assert_eq!(deleted.json()["revoked"].as_array().unwrap().len(), 100);
    let gone = events_of(&f, "role.deleted", 1).await;
    assert_eq!(gone[0].detail["tokens"]["count"], 101);
    assert_eq!(
        gone[0].detail["tokens"]["ids"].as_array().unwrap().len(),
        100
    );
}

// ------------------------------------------- what a token gives now (AC6) ----

async fn shown(f: &Fixture, id: &str, token: &str) -> serde_json::Value {
    let answer = get(f, &format!("/api/v1/tokens/{id}"), token).await;
    assert_eq!(answer.outcome(), (200, None), "{:?}", answer.json());
    answer.json()
}

/// The entry of a shown token that is written `text`.
fn gives_of(shown: &serde_json::Value, text: &str) -> serde_json::Value {
    shown["gives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["entry"] == text)
        .unwrap_or_else(|| panic!("no `{text}` in {shown}"))
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shown_token_says_what_it_gives_now() {
    use openseat_store::testing_roles::write_token_scopes;
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (collaborator, _) = account(&f, "pub-dev", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    let access = "/api/v1/spaces/sales/access";
    let rules = serde_json::json!({"visibility": "private", "rules": [
        {"principal_kind": "user", "principal": "pub-dev", "role": "collaborator"}
    ]});
    let given = call(&f, "PUT", access, &owner, Some(sales.revision), rules).await;
    assert_eq!(given.outcome(), (200, None), "{:?}", given.json());
    let role = log_reader(&f).await;
    let key = role["key"].as_str().unwrap().to_owned();
    let entries = ["read", "space-role:log-reader:sales"];
    let (_, id) = entry_token(&f, &collaborator, &entries).await;
    // A permission its account does not hold, as a role taken from the
    // account later leaves one.
    let stored = [
        "read".to_owned(),
        format!("space-role:{key}:sales"),
        "server.users.read".to_owned(),
    ];
    let row = id.parse().unwrap();
    let texts: Vec<&str> = stored.iter().map(String::as_str).collect();
    write_token_scopes(&f.app.store, row, &texts).await.unwrap();

    let seen = shown(&f, &id, &collaborator).await;
    assert_eq!(seen["scopes"], serde_json::json!(["read"]), "{seen}");
    assert_eq!(
        seen["entries"],
        serde_json::json!(["read", "space-role:log-reader:sales", "server.users.read"])
    );
    assert!(seen.get("value").is_none(), "{seen}");
    assert_eq!(seen["gives"].as_array().unwrap().len(), 3);
    let second = gives_of(&seen, "space-role:log-reader:sales");
    let both = serde_json::json!(["space.logs.read", "space.open"]);
    assert_eq!(second["permissions"], both, "{seen}");
    assert_eq!(second["held"], both, "{seen}");
    assert_eq!(second["spaces"], serde_json::json!(["sales"]));
    assert_eq!(second["spaces_more"], 0);
    let third = gives_of(&seen, "server.users.read");
    assert_eq!(
        third["permissions"],
        serde_json::json!(["server.users.read"])
    );
    assert_eq!(third["held"], serde_json::json!([]), "{seen}");

    // The account loses the space.
    let revision = f
        .app
        .store
        .space_by_name("sales")
        .await
        .unwrap()
        .unwrap()
        .revision;
    let none = serde_json::json!({"visibility": "private", "rules": []});
    let taken = call(&f, "PUT", access, &owner, Some(revision), none).await;
    assert_eq!(taken.outcome(), (200, None), "{:?}", taken.json());
    let seen = shown(&f, &id, &collaborator).await;
    let second = gives_of(&seen, "space-role:log-reader:sales");
    assert_eq!(second["held"], serde_json::json!([]), "{seen}");
    assert_eq!(second["spaces"], serde_json::json!([]), "{seen}");

    // A renamed role shows its new name.
    let renamed = call(
        &f,
        "PATCH",
        "/api/v1/roles/space/log-reader",
        &f.admin,
        role["revision"].as_i64(),
        serde_json::json!({"name": "log-viewer"}),
    )
    .await;
    assert_eq!(renamed.outcome(), (200, None), "{:?}", renamed.json());
    let seen = shown(&f, &id, &collaborator).await;
    gives_of(&seen, "space-role:log-viewer:sales");
    let listed = get(&f, "/api/v1/tokens", &collaborator).await.json();
    let mine = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id.as_str())
        .unwrap();
    assert_eq!(
        mine["entries"],
        serde_json::json!(["read", "space-role:log-viewer:sales", "server.users.read"])
    );

    // A key without a role.
    let gone = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62";
    let text = format!("space-role:{gone}");
    write_token_scopes(&f.app.store, row, &[&text])
        .await
        .unwrap();
    let seen = shown(&f, &id, &collaborator).await;
    let entry = gives_of(&seen, &text);
    assert_eq!(entry["role_deleted"], true, "{seen}");
    assert_eq!(entry["permissions"], serde_json::json!([]));

    let (_, admins) = entry_token(&f, &f.admin, &["admin"]).await;
    let seen = shown(&f, &admins, &f.admin).await;
    assert_eq!(
        gives_of(&seen, "admin")["permissions"],
        serde_json::json!(["*"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anothers_token_is_not_there_without_the_permission() {
    let f = fixture().await;
    let (vwr, _) = account(&f, "vwr", "viewer").await;
    let (_, admins) = entry_token(&f, &f.admin, &["read"]).await;
    let (_, theirs) = entry_token(&f, &vwr, &["read"]).await;
    let missing = openseat_types::id::TokenId::new().to_string();
    let path = |id: &str| format!("/api/v1/tokens/{id}");
    let refused = get(&f, &path(&admins), &vwr).await;
    let absent = get(&f, &path(&missing), &vwr).await;
    assert_eq!(refused.outcome(), (404, Some("request.not_found")));
    assert_eq!(absent.outcome(), (404, Some("request.not_found")));
    assert_eq!(refused.json()["message"], absent.json()["message"]);
    let malformed = get(&f, &path("nothing"), &vwr).await;
    assert_eq!(malformed.json()["message"], absent.json()["message"]);
    assert_eq!(shown(&f, &theirs, &f.admin).await["user"], "vwr");
    let (narrow, _) = entry_token(&f, &f.admin, &["read"]).await;
    let refused = get(&f, &path(&theirs), &narrow).await;
    assert_eq!(refused.outcome(), (404, Some("request.not_found")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shown_token_names_only_spaces_the_asker_may_open() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    make_space(&f, &owner, "sales").await;
    make_space(&f, &owner, "other").await;
    let (_, id) = entry_token(&f, &owner, &["read"]).await;
    let (narrow, _) = entry_token(&f, &owner, &["account.tokens", "space.open:sales"]).await;
    let seen = shown(&f, &id, &narrow).await;
    let read = gives_of(&seen, "read");
    assert_eq!(read["spaces"], serde_json::json!(["sales"]), "{seen}");
    assert_eq!(read["spaces_more"], 1);
    let seen = shown(&f, &id, &owner).await;
    let read = gives_of(&seen, "read");
    assert_eq!(read["spaces"], serde_json::json!(["other", "sales"]));
    assert_eq!(read["spaces_more"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_refusal_names_both_ways_to_a_server_permission() {
    let f = fixture().await;
    let (narrow, _) = entry_token(&f, &f.admin, &["account.read"]).await;
    let refused = get(&f, "/api/v1/admin/status", &narrow).await;
    assert_eq!(refused.outcome(), (403, Some("auth.forbidden")));
    assert_eq!(
        refused.json()["message"],
        "Your account holds `server.status.read`, but this token does not cover it. Sign in with \
         `openseat login --admin`, or make a token with the entry `server.status.read`."
    );
}

/// Clearing what the Rust builds of a space keep is deploying: by the role
/// in the space, by a token that names it, and by the galaxy that owns it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_a_cache_needs_deploy_in_the_space() {
    let f = fixture().await;
    let (owner, _) = account(&f, "pub-owner", "publisher").await;
    let (mgr, _) = account(&f, "mgr", "publisher").await;
    let (vwr, _) = account(&f, "vwr", "viewer").await;
    let (stranger, _) = account(&f, "pub-plain", "publisher").await;
    let sales = make_space(&f, &owner, "sales").await;
    make_space(&f, &owner, "other").await;
    let put = call(
        &f,
        "PUT",
        "/api/v1/spaces/sales/access",
        &owner,
        Some(sales.revision),
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": "mgr", "role": "collaborator"},
            {"principal_kind": "user", "principal": "vwr", "role": "viewer"},
        ]}),
    )
    .await;
    assert_eq!(put.outcome(), (200, None));
    let clear = async |token: &str, space: &str| {
        let path = format!("/api/v1/spaces/{space}/cache/clear");
        let body = Body::empty();
        send(&f, "POST", &path, token, body).await
    };
    let (ci, _) = entry_token(&f, &owner, &["space.deploy:other"]).await;
    assert_eq!(clear(&vwr, "sales").await.status, 403);
    assert_eq!(clear(&stranger, "sales").await.status, 404);
    // As the neighbours: a token is told of a space that it names none of.
    let restart = "/api/v1/spaces/sales/restart";
    let neighbour = send(&f, "POST", restart, &ci, Body::empty()).await;
    assert_eq!(clear(&ci, "sales").await.outcome(), neighbour.outcome());
    assert!([403, 404].contains(&neighbour.status.as_u16()));
    {
        use openseat_store::repo::CargoCacheRepo;
        let generation = f.app.store.cargo_cache_generation(sales.id).await.unwrap();
        assert_eq!(generation, 0, "no refusal changed anything");
    }
    let cleared = clear(&mgr, "sales").await;
    assert_eq!(cleared.status, 200);
    assert_eq!(
        cleared.json(),
        serde_json::json!({
            "generation": 1, "freed_bytes": 0,
            "serving_from_cache": false, "deploying_from_cache": false
        })
    );
    assert_eq!(clear(&ci, "other").await.json()["generation"], 1);
    let events = events_of(&f, "cache.cleared", 2).await;
    for event in &events {
        assert_eq!(
            event.detail,
            serde_json::json!({"generation": 1, "freed_bytes": 0})
        );
    }

    // A space of a galaxy: who deploys there clears there.
    let made = call(
        &f,
        "POST",
        "/api/v1/galaxies",
        &f.admin,
        None,
        serde_json::json!({"name": "analytics", "owner": "pub-plain"}),
    )
    .await;
    assert_eq!(made.status, 201, "{:?}", made.json());
    let made = call(
        &f,
        "POST",
        "/api/v1/galaxies/analytics/spaces",
        &stranger,
        None,
        serde_json::json!({"name": "shared", "type": "fastapi"}),
    )
    .await;
    assert_eq!(made.status, 201, "{:?}", made.json());
    assert_eq!(clear(&owner, "shared").await.status, 404);
    assert_eq!(clear(&stranger, "shared").await.status, 200);
}

/// The real Hub binary and the real command line: what `docs/cli.md` says
/// a CI token needs is what it needs, and each entry of it is needed.
#[test]
fn a_ci_token_deploys_one_space_and_nothing_else() {
    let mut hub = common::Hub::new();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(common::ADMIN_PASSWORD), true)
        .ok();
    for name in ["pub-owner", "pub-plain"] {
        let made = hub
            .cli(
                "admin",
                None,
                &[
                    "--json",
                    "admin",
                    "users",
                    "create",
                    name,
                    "--role",
                    "publisher",
                ],
                None,
            )
            .ok();
        let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
        let otp = user["one_time_password"].as_str().unwrap().to_owned();
        hub.login(name, name, &otp, Some(PASSWORD), false).ok();
    }
    // A directory that deploys a space of a name, a script that says so.
    let project = |name: &str| {
        let dir = hub.dir.path().join("projects").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("openseat.toml"),
            format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join("main.sh"), "#!/bin/bash\necho ran\n").unwrap();
        dir
    };
    let (sales, other, fresh) = (project("sales"), project("other"), project("fresh"));
    hub.cli("pub-owner", Some(&sales), &["deploy"], None).ok();
    hub.cli("pub-owner", Some(&other), &["deploy"], None).ok();
    let owner_token = hub.token("pub-owner");
    let access = |rules: &str| {
        let space = hub.api("GET", "/api/v1/spaces/sales", Some(&owner_token), None);
        let revision = space.json()["revision"].as_i64().unwrap();
        let body = format!(r#"{{"visibility":"private","rules":{rules}}}"#);
        let answer = common::http(
            hub.port,
            "PUT",
            &hub.hub_host(),
            "/api/v1/spaces/sales/access",
            &[
                ("Authorization", &format!("Bearer {owner_token}")),
                ("Content-Type", "application/json"),
                ("If-Match", &revision.to_string()),
            ],
            Some(body.as_bytes()),
        );
        assert_eq!(answer.status, 200, "{}", answer.text());
    };
    access(r#"[{"principal_kind":"user","principal":"pub-plain","role":"collaborator"}]"#);

    let make = |profile: &str, entries: &[String]| {
        let mut args = vec!["--json", "tokens", "create", "--label", "ci"];
        for entry in entries {
            args.extend(["--scope", entry]);
        }
        hub.cli(profile, None, &args, None)
    };
    let value = |profile: &str, entries: &[String]| {
        let made = make(profile, entries).ok();
        let token: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
        token["value"].as_str().unwrap().to_owned()
    };
    let with = |token: &str, dir: &std::path::Path, args: &[&str]| {
        let mut command = common::cli_command(&hub.dir.path().join("cli").join("ci"), args);
        command
            .current_dir(dir)
            .env("OPENSEAT_SERVER", hub.hub_origin())
            .env("OPENSEAT_TOKEN", token);
        common::run(command, None)
    };
    let documented = [
        "space.deploy:sales",
        "space.logs.read:sales",
        "space.deployments.read:sales",
    ]
    .map(str::to_owned);
    let ci = value("pub-plain", &documented);
    let deployed = with(&ci, &sales, &["deploy"]).ok();
    assert!(
        deployed.all().contains("nothing is restored"),
        "{}",
        deployed.all()
    );

    // Another space, the secrets and the tokens are not for it.
    for (dir, args) in [
        (&other, &["deploy"][..]),
        (&sales, &["secrets", "list", "--space", "sales"][..]),
        (&sales, &["tokens", "list"][..]),
    ] {
        let ran = with(&ci, dir, args);
        assert_ne!(ran.code, 0, "{args:?}: {}", ran.all());
    }

    // Each of the first two left out in turn: `docs/cli.md` says what then
    // fails. The third is read only when the log ends early.
    for (left_out, says) in [
        ("space.deploy:sales", "space.deploy"),
        ("space.logs.read:sales", "space.logs.read"),
    ] {
        let rest: Vec<String> = documented
            .iter()
            .filter(|e| *e != left_out)
            .cloned()
            .collect();
        let token = value("pub-plain", &rest);
        let ran = with(&token, &sales, &["deploy"]);
        assert_ne!(ran.code, 0, "without {left_out}: {}", ran.all());
        assert!(
            ran.all().contains(says),
            "without {left_out}: {}",
            ran.all()
        );
    }

    // A space that is not there yet: the entries of a publisher cannot name
    // it, an administrator's can, and the word `deploy:<space>` can be
    // asked by both.
    let new_space = |name: &str| {
        [
            format!("server.spaces.create:{name}"),
            format!("space.deploy:{name}"),
            format!("space.logs.read:{name}"),
        ]
    };
    let refused = make("pub-plain", &new_space("fresh"));
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("token.scope_not_held"),
        "{}",
        refused.all()
    );
    let word = value("pub-plain", &["deploy:fresh".to_owned()]);
    with(&word, &fresh, &["deploy"]).ok();
    let newer = project("newer");
    let without = value("admin", &new_space("newer")[1..]);
    let ran = with(&without, &newer, &["deploy"]);
    assert_ne!(ran.code, 0, "{}", ran.all());
    assert!(ran.all().contains("server.spaces.create"), "{}", ran.all());
    let admins = value("admin", &new_space("newer"));
    with(&admins, &newer, &["deploy"]).ok();

    // Its account leaves the space: the token stays, and deploys nothing.
    access("[]");
    let ran = with(&ci, &sales, &["deploy"]);
    assert_ne!(ran.code, 0, "{}", ran.all());
}
