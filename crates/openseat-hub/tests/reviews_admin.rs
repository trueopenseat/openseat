//! Dashboard piece D4a: the reviews of an account or a group (design
//! `dashboard.md`, §4, §5; decisions DB-5, DB-18, DB-26): an administrator
//! who signed in afresh prepares one with the dashboard's token, reads it in
//! words on a page of the Hub's own, agrees to it with the password and the
//! name, and the Hub makes it as the person.
//!
//! Host names are made up: the Hub is `localhost`, the dashboard `dash.test`.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use common::Reply;
use openseat_auth::dashboard::challenge_of;
use openseat_store::repo::{GroupRepo, IntegrationRepo, ReviewRepo, SessionRepo, UserRepo};
use plain_hub::{PASSWORD, PlainHub};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;

const ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.test\"\n";
const MINUTE: i64 = 60_000;

fn dash_origin(hub: &PlainHub) -> String {
    format!("http://dash.test:{}", hub.port)
}

/// A dashboard token for the browser with `cookie`; `secret` tells browsers
/// apart.
fn token_of(hub: &PlainHub, cookie: &str, secret: &str) -> String {
    let s = format!("{secret:0>43}");
    let path = format!("/auth/dashboard?challenge={}&state=st", challenge_of(&s));
    let reply = hub.page(Some(cookie), &path);
    assert_eq!(reply.status, 302, "{}", reply.text());
    let at = reply.header("location").unwrap().to_owned();
    let code = at
        .split_once("code=")
        .unwrap()
        .1
        .split('&')
        .next()
        .unwrap()
        .to_owned();
    let origin = dash_origin(hub);
    let body = json!({ "code": code, "secret": s }).to_string();
    let reply = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/api/v1/auth/dashboard-token",
        &[
            ("Origin", &origin),
            ("Sec-Fetch-Site", "same-site"),
            ("Content-Type", "application/json"),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["token"].as_str().unwrap().to_owned()
}

fn call(hub: &PlainHub, method: &str, path: &str, token: &str, body: Option<&Value>) -> Reply {
    let origin = dash_origin(hub);
    let bearer = format!("Bearer {token}");
    let text = body.map(Value::to_string);
    let mut headers = vec![
        ("Authorization", bearer.as_str()),
        ("Origin", origin.as_str()),
        ("Sec-Fetch-Site", "same-site"),
    ];
    if text.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    common::http(
        hub.port,
        method,
        &hub.host(),
        path,
        &headers,
        text.as_deref().map(str::as_bytes),
    )
}

fn code_of(reply: &Reply) -> String {
    reply.json()["code"].as_str().unwrap_or_default().to_owned()
}

fn agree(hub: &PlainHub, cookie: &str, id: &str, password: &str, confirm: &str) -> Reply {
    let origin = hub.origin();
    let body = format!(
        "password={}&confirm={}",
        password.replace(' ', "+"),
        confirm
    );
    common::http(
        hub.port,
        "POST",
        &hub.host(),
        &format!("/auth/review/{id}"),
        &[
            ("Cookie", cookie),
            ("Origin", &origin),
            ("Sec-Fetch-Site", "same-origin"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(body.as_bytes()),
    )
}

/// A session of `name` that signed in `age` ago by proof (`None`: by no
/// proof), with its cookie.
fn cookie_aged(hub: &PlainHub, name: &str, mark: char, age: Option<i64>) -> String {
    use openseat_auth::session::CookieKind;
    use openseat_store::model::Session;
    use openseat_types::id::SessionId;
    let value = mark.to_string().repeat(43);
    hub.runtime.block_on(async {
        let user = hub.app.store.user_by_name(name).await.unwrap().unwrap();
        let now = hub.app.now();
        let session = Session {
            id: SessionId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            user_id: user.id,
            value_hash: openseat_secrets::token_hash(&value),
            expires_at: now + 3_600_000,
            last_seen_at: now,
            signed_in_at: age.map(|age| now - age),
            not_after: None,
        };
        hub.app.store.insert_session(&session).await.unwrap();
        let cookie = hub
            .app
            .auth
            .cookies()
            .set(CookieKind::Session, &value, false)
            .unwrap();
        cookie.split(';').next().unwrap().to_owned()
    })
}

struct World {
    hub: PlainHub,
    cookie: String,
    token: String,
}

/// A Hub with the dashboard on, and the administrator `admin` with a session
/// that signed in just now and a dashboard token.
fn world() -> World {
    let hub = PlainHub::start(ON);
    let cookie = hub.cookie_of("admin");
    let token = token_of(&hub, &cookie, "admin-1");
    World { hub, cookie, token }
}

impl World {
    fn prepare(&self, change: Value) -> Reply {
        let body = json!({ "changes": [change], "return_to": "/admin/users" });
        call(
            &self.hub,
            "POST",
            "/api/v1/reviews",
            &self.token,
            Some(&body),
        )
    }

    fn prepared(&self, change: Value) -> String {
        let reply = self.prepare(change);
        assert_eq!(reply.status, 201, "{}", reply.text());
        reply.json()["id"].as_str().unwrap().to_owned()
    }

    fn page(&self, id: &str) -> Reply {
        self.hub
            .page(Some(&self.cookie), &format!("/auth/review/{id}"))
    }

    fn agree(&self, id: &str, name: &str) -> Reply {
        agree(&self.hub, &self.cookie, id, PASSWORD, name)
    }

    fn user(&self, name: &str) -> Option<openseat_store::model::User> {
        self.hub
            .runtime
            .block_on(self.hub.app.store.user_by_name(name))
            .unwrap()
    }

    fn group_members(&self, name: &str) -> Option<Vec<String>> {
        self.hub.runtime.block_on(async {
            let store = &self.hub.app.store;
            let group = store.group_by_name(name).await.unwrap()?;
            let mut names: Vec<String> = store
                .list_group_members(group.id)
                .await
                .unwrap()
                .into_iter()
                .map(|u| u.name)
                .collect();
            names.sort();
            Some(names)
        })
    }

    fn row(&self, id: &str) -> openseat_store::model::Review {
        self.hub
            .runtime
            .block_on(self.hub.app.store.review(id))
            .unwrap()
            .unwrap()
    }

    fn admin_api(&self, method: &str, path: &str, body: Option<&str>) -> Reply {
        self.hub.api(method, path, Some(&self.hub.admin), body)
    }
}

fn one_time_password_of(page: &Reply) -> String {
    let text = page.text();
    let at = text.find("<code>").expect("the page shows the password") + "<code>".len();
    text[at..text.find("</code>").unwrap()].to_owned()
}

#[test]
fn an_account_is_created_by_a_strong_review_and_its_one_time_password_is_shown_once() {
    let w = world();
    let reply = w.prepare(json!({
        "kind": "user_create", "name": "dora", "email": "dora@example.test", "role": "publisher"
    }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    let review = reply.json();
    assert_eq!(review["strength"], "strong");
    assert_eq!(review["object"], json!({ "kind": "user", "name": "dora" }));
    assert!(review.get("space").is_none(), "{review}");
    let id = review["id"].as_str().unwrap().to_owned();
    // Nothing is made by preparing it.
    assert!(w.user("dora").is_none());
    // The page names the account, says what it is, and asks for the
    // password and the name.
    let page = w.page(&id);
    assert_eq!(page.status, 200, "{}", page.text());
    let text = page.text();
    assert!(text.contains("change the account"), "{text}");
    assert!(
        text.contains("The account dora is created with the role publisher"),
        "{text}"
    );
    assert!(text.contains("type the name of the account"), "{text}");
    assert!(text.contains("name=\"password\""), "{text}");
    // A wrong name burns nothing.
    let wrong = w.agree(&id, "dorah");
    assert_eq!(wrong.status, 400, "{}", wrong.text());
    assert!(w.user("dora").is_none());
    let done = w.agree(&id, "dora");
    assert_eq!(done.status, 200, "{}", done.text());
    assert_eq!(done.header("cache-control"), Some("no-store"));
    let otp = one_time_password_of(&done);
    assert!(otp.len() >= 12, "{otp}");
    let made = w.user("dora").expect("made");
    assert_eq!(made.email.as_deref(), Some("dora@example.test"));
    assert!(made.must_change_password);
    // The password is the one that signs the account in, and it is kept
    // nowhere in the review.
    let signed_in = w.hub.runtime.block_on(w.hub.app.auth.sign_in(
        "dora",
        &otp,
        std::net::IpAddr::from([127, 0, 0, 1]),
    ));
    assert_eq!(
        signed_in.err().map(|e| e.code),
        Some(openseat_types::ErrorCode::AuthPasswordChangeRequired),
        "the one-time password is the account's, to be changed at the first sign-in"
    );
    let row = w.row(&id);
    assert!(!row.changes.contains(&otp), "{}", row.changes);
    assert_eq!(row.outcome.as_deref(), Some("done"));
    // The review is used once, and its page never shows the password again.
    let again = w.agree(&id, "dora");
    assert_eq!(again.status, 409, "{}", again.text());
    assert!(!w.page(&id).text().contains(&otp));
}

#[test]
fn a_role_is_changed_an_account_disabled_enabled_and_its_password_reset() {
    let w = world();
    let _ = w.hub.person("erin", "viewer");
    // Role.
    let id = w.prepared(json!({ "kind": "user_role", "name": "erin", "role": "publisher" }));
    let text = w.page(&id).text();
    assert!(text.contains("changes from viewer to publisher."), "{text}");
    assert_eq!(w.agree(&id, "erin").status, 303);
    assert_eq!(
        w.user("erin").unwrap().role,
        openseat_store::model::ServerRole::Publisher
    );
    // Disable: its sessions end.
    let id = w.prepared(json!({ "kind": "user_disable", "name": "erin" }));
    assert!(
        w.page(&id)
            .text()
            .contains("is disabled: it cannot sign in")
    );
    assert_eq!(w.agree(&id, "erin").status, 303);
    assert!(w.user("erin").unwrap().disabled);
    // Enable.
    let id = w.prepared(json!({ "kind": "user_enable", "name": "erin" }));
    assert_eq!(w.agree(&id, "erin").status, 303);
    assert!(!w.user("erin").unwrap().disabled);
    // Reset: a one-time password, shown once.
    let id = w.prepared(json!({ "kind": "user_reset_password", "name": "erin" }));
    let done = w.agree(&id, "erin");
    assert_eq!(done.status, 200, "{}", done.text());
    let otp = one_time_password_of(&done);
    assert!(w.user("erin").unwrap().must_change_password);
    let signed_in = w.hub.runtime.block_on(w.hub.app.auth.sign_in(
        "erin",
        &otp,
        std::net::IpAddr::from([127, 0, 0, 1]),
    ));
    assert_eq!(
        signed_in.err().map(|e| e.code),
        Some(openseat_types::ErrorCode::AuthPasswordChangeRequired)
    );
}

#[test]
fn a_group_is_created_changed_in_its_members_and_deleted() {
    let w = world();
    for name in ["fay", "gus", "hal"] {
        let _ = w.hub.person(name, "viewer");
    }
    let id = w.prepared(json!({
        "kind": "group_create", "name": "staff", "members": ["fay", "gus"]
    }));
    let text = w.page(&id).text();
    assert!(
        text.contains("The group staff is created with the members fay (id"),
        "{text}"
    );
    assert!(text.contains("type the name of the group"), "{text}");
    assert_eq!(w.agree(&id, "staff").status, 303);
    assert_eq!(
        w.group_members("staff"),
        Some(vec!["fay".into(), "gus".into()])
    );
    let id = w.prepared(json!({
        "kind": "group_members", "name": "staff", "add": ["hal"], "remove": ["fay"]
    }));
    let text = w.page(&id).text();
    assert!(text.contains("gains hal (id"), "{text}");
    assert!(text.contains("loses fay (id"), "{text}");
    assert_eq!(w.agree(&id, "staff").status, 303);
    assert_eq!(
        w.group_members("staff"),
        Some(vec!["gus".into(), "hal".into()])
    );
    let id = w.prepared(json!({ "kind": "group_delete", "name": "staff" }));
    assert!(
        w.page(&id)
            .text()
            .contains("is deleted, with its memberships")
    );
    assert_eq!(w.agree(&id, "staff").status, 303);
    assert_eq!(w.group_members("staff"), None);
}

#[test]
fn what_the_route_would_refuse_is_refused_when_the_review_is_prepared() {
    let w = world();
    let _ = w.hub.person("ivy", "viewer");
    w.hub.group("crew", &["ivy"]);
    let refused = |change: Value, why: &str| {
        let reply = w.prepare(change.clone());
        assert!(
            reply.status >= 400,
            "{why}: {change} was prepared: {}",
            reply.text()
        );
        assert!(!reply.text().contains("\"id\""), "{why}: {}", reply.text());
        reply
    };
    refused(
        json!({ "kind": "user_create", "name": "ivy", "role": "viewer" }),
        "name taken",
    );
    refused(
        json!({ "kind": "user_create", "name": "-bad", "role": "viewer" }),
        "name invalid",
    );
    refused(
        json!({ "kind": "user_role", "name": "nobody", "role": "viewer" }),
        "no such user",
    );
    refused(
        json!({ "kind": "user_role", "name": "ivy", "role": "viewer" }),
        "no change",
    );
    refused(
        json!({ "kind": "user_enable", "name": "ivy" }),
        "enabled already",
    );
    let r = refused(
        json!({ "kind": "user_role", "name": "ivy", "role": "log-reader" }),
        "unknown role",
    );
    assert_eq!(code_of(&r), "role.not_found");
    let r = refused(
        json!({ "kind": "user_create", "name": "una", "role": "unknown" }),
        "unknown role",
    );
    assert_eq!(code_of(&r), "role.not_found");
    // The last administrator is neither demoted nor disabled.
    let last = refused(
        json!({ "kind": "user_role", "name": "admin", "role": "viewer" }),
        "last admin",
    );
    assert!(last.text().contains("administrator"), "{}", last.text());
    refused(
        json!({ "kind": "user_disable", "name": "admin" }),
        "last admin",
    );
    refused(
        json!({ "kind": "group_create", "name": "crew", "members": [] }),
        "group taken",
    );
    refused(
        json!({ "kind": "group_create", "name": "x", "members": ["nobody"] }),
        "no such member",
    );
    refused(
        json!({ "kind": "group_members", "name": "crew", "add": ["ivy"] }),
        "already a member",
    );
    refused(
        json!({ "kind": "group_members", "name": "crew", "remove": ["admin"] }),
        "not a member",
    );
    refused(
        json!({ "kind": "group_members", "name": "crew", "add": ["admin"], "remove": ["admin"] }),
        "both",
    );
    refused(
        json!({ "kind": "group_members", "name": "nogroup", "add": ["ivy"] }),
        "no such group",
    );
    refused(
        json!({ "kind": "group_delete", "name": "nogroup" }),
        "no such group",
    );
    // One change, and no space.
    let two = json!({
        "changes": [
            { "kind": "user_enable", "name": "ivy" },
            { "kind": "user_create", "name": "jo", "role": "viewer" }
        ],
        "return_to": "/"
    });
    assert!(call(&w.hub, "POST", "/api/v1/reviews", &w.token, Some(&two)).status >= 400);
    let with_space = json!({
        "space": "report",
        "changes": [{ "kind": "user_create", "name": "jo", "role": "viewer" }],
        "return_to": "/"
    });
    assert!(
        call(
            &w.hub,
            "POST",
            "/api/v1/reviews",
            &w.token,
            Some(&with_space)
        )
        .status
            >= 400
    );
    let none = json!({
        "changes": [{ "kind": "settings", "settings": {} }],
        "return_to": "/"
    });
    assert_eq!(
        call(&w.hub, "POST", "/api/v1/reviews", &w.token, Some(&none)).status,
        400
    );
    // Nothing was made.
    assert!(w.user("jo").is_none());
    assert_eq!(w.group_members("crew"), Some(vec!["ivy".into()]));
}

#[test]
fn only_an_administrator_with_a_fresh_sign_in_prepares_one() {
    let w = world();
    let change = json!({ "kind": "user_create", "name": "kit", "role": "viewer" });
    // A publisher is refused by the role.
    let _ = w.hub.person("lee", "publisher");
    let lee = token_of(&w.hub, &w.hub.cookie_of("lee"), "lee-1");
    let body = json!({ "changes": [change.clone()], "return_to": "/" });
    let reply = call(&w.hub, "POST", "/api/v1/reviews", &lee, Some(&body));
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code_of(&reply), "auth.forbidden");
    // An administrator whose session signed in 16 minutes ago, or by no
    // proof, is asked to sign in afresh; at 14 minutes it is accepted.
    for (mark, age, ok) in [
        ('a', Some(16 * MINUTE), false),
        ('b', None, false),
        ('c', Some(14 * MINUTE), true),
    ] {
        let cookie = cookie_aged(&w.hub, "admin", mark, age);
        let token = token_of(&w.hub, &cookie, &format!("t-{mark}"));
        let reply = call(&w.hub, "POST", "/api/v1/reviews", &token, Some(&body));
        if ok {
            assert_eq!(reply.status, 201, "{}", reply.text());
        } else {
            assert_eq!(reply.status, 403, "{}", reply.text());
            assert_eq!(code_of(&reply), "auth.fresh_signin_required");
        }
    }
    // A token of the person's own makes no review (design §5).
    let reply = w.hub.api(
        "POST",
        "/api/v1/reviews",
        Some(&w.hub.admin),
        Some(&body.to_string()),
    );
    assert_eq!(code_of(&reply), "auth.review_required");
    assert!(w.user("kit").is_none());
}

#[test]
fn a_change_in_between_refuses_the_review_and_nothing_is_made() {
    let w = world();
    for name in ["mia", "ned"] {
        let _ = w.hub.person(name, "viewer");
    }
    w.hub.group("team", &["mia"]);
    // The account changed (its revision moved).
    let id = w.prepared(json!({ "kind": "user_role", "name": "mia", "role": "publisher" }));
    let revision = w.user("mia").unwrap().revision.to_string();
    let patched = common::http(
        w.hub.port,
        "PATCH",
        &w.hub.host(),
        "/api/v1/users/mia",
        &[
            ("Authorization", &format!("Bearer {}", w.hub.admin)),
            ("Content-Type", "application/json"),
            ("If-Match", &revision),
        ],
        Some(br#"{"email":"mia@example.test"}"#),
    );
    assert_eq!(patched.status, 200, "{}", patched.text());
    let failed = w.agree(&id, "mia");
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert!(
        failed.text().contains("changed after this review"),
        "{}",
        failed.text()
    );
    assert_eq!(
        w.user("mia").unwrap().role,
        openseat_store::model::ServerRole::Viewer
    );
    assert_eq!(
        w.row(&id)
            .outcome
            .as_deref()
            .map(|o| o.split(' ').next().unwrap().to_owned()),
        Some("review.object_changed".into())
    );
    // The members of a group changed.
    let id = w.prepared(json!({ "kind": "group_members", "name": "team", "add": ["ned"] }));
    let put = w.admin_api("GET", "/api/v1/groups/team", None).json();
    let reply = common::http(
        w.hub.port,
        "PUT",
        &w.hub.host(),
        "/api/v1/groups/team",
        &[
            ("Authorization", &format!("Bearer {}", w.hub.admin)),
            ("Content-Type", "application/json"),
            ("If-Match", &put["revision"].to_string()),
        ],
        Some(br#"{"name":"team","members":["mia","ned"]}"#),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(w.agree(&id, "team").status, 409);
    // A group deleted, and a name taken since.
    let id = w.prepared(json!({ "kind": "group_delete", "name": "team" }));
    let reply = w.admin_api("DELETE", "/api/v1/groups/team", None);
    assert_eq!(reply.status, 204, "{}", reply.text());
    assert_eq!(w.agree(&id, "team").status, 409);
    let id = w.prepared(json!({ "kind": "user_create", "name": "oz", "role": "viewer" }));
    let _ = w.hub.person("oz", "viewer");
    assert_eq!(w.agree(&id, "oz").status, 409);
    assert_eq!(
        w.user("oz").unwrap().role,
        openseat_store::model::ServerRole::Viewer
    );
}

/// A Hub whose provider `corp` (the host's accounts) maps the provider's group
/// `developers` to the group `devs`, with the administrator `boss`, whose
/// session signed in just now and who has a dashboard token.
fn world_with_a_provider() -> World {
    let secret = tempfile::Builder::new()
        .prefix("osc")
        .tempdir_in("/tmp")
        .unwrap();
    let file = secret.path().join("secret");
    std::fs::write(&file, "x").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let hub = PlainHub::start(&format!(
        "{ON}[auth]\n[[auth.providers]]\nid = \"corp\"\nname = \"Corp\"\ntype = \"oidc\"\n\
         issuer = \"https://idp.example.test\"\nclient_id = \"hub\"\n\
         client_secret_file = \"{}\"\ncreate_accounts = [\"developers\"]\n\
         [auth.providers.group_map]\ndevelopers = \"devs\"\n",
        file.display()
    ));
    std::mem::forget(secret);
    let cookie = hub.cookie_of("admin");
    let token = token_of(&hub, &cookie, "admin-1");
    World { hub, cookie, token }
}

#[test]
fn a_group_of_a_provider_and_a_name_the_provider_maps_are_refused_when_prepared() {
    let w = world_with_a_provider();
    let _ = w.hub.person("pat", "viewer");
    // A group whose members come from the provider.
    w.hub.runtime.block_on(async {
        use openseat_store::model::Group;
        use openseat_types::id::GroupId;
        let now = w.hub.app.now();
        w.hub
            .app
            .store
            .insert_group(&Group {
                id: GroupId::new(),
                created_at: now,
                updated_at: now,
                revision: 1,
                name: "from-corp".to_owned(),
                source: "corp".to_owned(),
            })
            .await
            .unwrap();
    });
    let reply = w.prepare(json!({ "kind": "group_members", "name": "from-corp", "add": ["pat"] }));
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(
        reply.text().contains("belongs to the sign-in provider"),
        "{}",
        reply.text()
    );
    // A name the provider's map makes the provider's.
    // (The Hub made the group `devs` when it started; with it gone, the name
    // is still the provider's.)
    let gone = w.admin_api("DELETE", "/api/v1/groups/devs", None);
    assert!(gone.status == 204 || gone.status == 404, "{}", gone.text());
    let reply = w.prepare(json!({ "kind": "group_create", "name": "devs", "members": [] }));
    assert!(reply.status >= 400, "{}", reply.text());
    assert_eq!(code_of(&reply), "conflict.name_taken", "{}", reply.text());
    assert!(reply.text().contains("group_map"), "{}", reply.text());
    assert!(w.group_members("devs").is_none());
}

#[test]
fn an_administrator_cannot_prepare_or_agree_to_a_review_that_locks_themselves_out() {
    let w = world();
    // Another administrator exists: the refusal does not depend on it.
    let _ = w.hub.person("boss", "admin");
    for change in [
        json!({ "kind": "user_disable", "name": "admin" }),
        json!({ "kind": "user_role", "name": "admin", "role": "viewer" }),
        json!({ "kind": "user_role", "name": "admin", "role": "publisher" }),
    ] {
        let reply = w.prepare(change.clone());
        assert_eq!(reply.status, 409, "{change}: {}", reply.text());
        assert_eq!(code_of(&reply), "user.self_lockout", "{}", reply.text());
        assert!(!reply.text().contains("\"id\""), "{}", reply.text());
    }
    // The same changes to the other administrator are prepared.
    let id = w.prepared(json!({ "kind": "user_role", "name": "boss", "role": "viewer" }));
    w.prepared(json!({ "kind": "user_disable", "name": "boss" }));
    // A review that names the person's own account when it is agreed to (made
    // here from one that named the other administrator) makes nothing.
    let mut row = w.row(&id);
    let me = w.user("admin").unwrap();
    let mut changes: Value = serde_json::from_str(&row.changes).unwrap();
    for change in changes.as_array_mut().unwrap() {
        change["name"] = json!("admin");
        change["id"] = json!(me.id.to_string());
        change["revision"] = json!(me.revision);
    }
    row.id = format!("{}x", &row.id[..row.id.len() - 1]);
    row.changes = changes.to_string();
    w.hub
        .runtime
        .block_on(w.hub.app.store.insert_review(&row, 100, w.hub.app.now()))
        .unwrap();
    let failed = w.agree(&row.id, "boss");
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert!(failed.text().contains("own account"), "{}", failed.text());
    assert_eq!(
        w.row(&row.id)
            .outcome
            .as_deref()
            .map(|o| o.split(' ').next().unwrap().to_owned()),
        Some("user.self_lockout".into())
    );
    let me = w.user("admin").unwrap();
    assert_eq!(me.role, openseat_store::model::ServerRole::Admin);
    assert!(!me.disabled);
    // The review of the other administrator is agreed to.
    let done = w.agree(&id, "boss");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(
        w.user("boss").unwrap().role,
        openseat_store::model::ServerRole::Viewer
    );
}

#[test]
fn an_administrator_demoted_or_disabled_before_agreeing_makes_nothing() {
    let w = world();
    for name in ["boss", "chief"] {
        let _ = w.hub.person(name, "admin");
    }
    for (who, how) in [
        ("boss", json!({ "role": "viewer" })),
        ("chief", json!({ "disabled": true })),
    ] {
        let cookie = w.hub.cookie_of(who);
        let token = token_of(&w.hub, &cookie, &format!("{who}-1"));
        let body = json!({
            "changes": [{ "kind": "user_create", "name": format!("by-{who}"), "role": "viewer" }],
            "return_to": "/"
        });
        let made = call(&w.hub, "POST", "/api/v1/reviews", &token, Some(&body));
        assert_eq!(made.status, 201, "{}", made.text());
        let id = made.json()["id"].as_str().unwrap().to_owned();
        // Another administrator changes the person before they agree.
        let revision = w.user(who).unwrap().revision.to_string();
        let patched = common::http(
            w.hub.port,
            "PATCH",
            &w.hub.host(),
            &format!("/api/v1/users/{who}"),
            &[
                ("Authorization", &format!("Bearer {}", w.hub.admin)),
                ("Content-Type", "application/json"),
                ("If-Match", &revision),
            ],
            Some(how.to_string().as_bytes()),
        );
        assert_eq!(patched.status, 200, "{}", patched.text());
        let reply = agree(&w.hub, &cookie, &id, PASSWORD, &format!("by-{who}"));
        if who == "boss" {
            // Still signed in, no longer an administrator.
            assert_eq!(reply.status, 403, "{who}: {}", reply.text());
        } else {
            // The disabled account's sessions ended: sent to sign in.
            assert_eq!(reply.status, 303, "{who}: {}", reply.text());
            assert!(
                reply
                    .header("location")
                    .unwrap()
                    .starts_with("/auth/signin"),
                "{:?}",
                reply.header("location")
            );
        }
        assert!(w.user(&format!("by-{who}")).is_none(), "{who} made it");
    }
}

#[test]
fn a_member_gone_in_between_or_an_account_made_again_refuses_the_review() {
    let w = world();
    for name in ["mia", "ned", "oz"] {
        let _ = w.hub.person(name, "viewer");
    }
    w.hub.group("crew", &["mia", "ned"]);
    let delete_ned = || {
        let reply = w.admin_api("DELETE", "/api/v1/users/ned", None);
        assert_eq!(reply.status, 204, "{}", reply.text());
    };
    // A member account is deleted while a review of the group waits: the
    // group's revision does not move, the list of members does.
    let before = w.admin_api("GET", "/api/v1/groups/crew", None).json()["revision"].clone();
    let id = w.prepared(json!({ "kind": "group_delete", "name": "crew" }));
    delete_ned();
    assert_eq!(
        w.admin_api("GET", "/api/v1/groups/crew", None).json()["revision"],
        before,
        "the group's revision did not move"
    );
    let failed = w.agree(&id, "crew");
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert_eq!(w.group_members("crew"), Some(vec!["mia".into()]));
    // The words give each member with the id.
    let _ = w.hub.person("ned", "viewer");
    let id = w.prepared(json!({ "kind": "group_members", "name": "crew", "add": ["ned"] }));
    let text = w.page(&id).text();
    let ned = w.user("ned").unwrap();
    assert!(text.contains(&format!("ned (id {})", ned.id)), "{text}");
    // An account made again under the name is another account.
    delete_ned();
    let _ = w.hub.person("ned", "viewer");
    let failed = w.agree(&id, "crew");
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert_eq!(w.group_members("crew"), Some(vec!["mia".into()]));
    let id = w.prepared(json!({ "kind": "user_role", "name": "oz", "role": "publisher" }));
    let reply = w.admin_api("DELETE", "/api/v1/users/oz", None);
    assert_eq!(reply.status, 204, "{}", reply.text());
    let _ = w.hub.person("oz", "viewer");
    let failed = w.agree(&id, "oz");
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert_eq!(
        w.user("oz").unwrap().role,
        openseat_store::model::ServerRole::Viewer
    );
}

#[test]
fn free_text_in_the_words_is_made_visible() {
    let w = world();
    let reply = w.prepare(json!({
        "kind": "user_create", "name": "pia", "email": "pia@example.test\u{202e}gnp", "role": "viewer"
    }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let text = w.page(&id).text();
    assert!(!text.contains('\u{202e}'), "{text}");
    assert!(
        text.contains("example.test\u{27e8}202e\u{27e9}gnp") || text.contains("202e"),
        "{text}"
    );
}

// ---- D4b: integrations and backends ----------------------------------------

const SECRET: &str = "TOPSECRET-client-secret-1";

/// The request that registers an `oauth2` integration of kind `user`, as
/// the route takes it.
fn corp_git(name: &str) -> Value {
    json!({
        "name": name, "template": "oauth2", "kind": "user",
        "display_name": "Corp Git",
        "authorize_url": "https://git.example.test/authorize",
        "token_url": "https://git.example.test/token",
        "userinfo_url": "https://git.example.test/user",
        "client_id": "hub-client", "client_secret": SECRET, "scopes": ["read"]
    })
}

impl World {
    fn integration(&self, name: &str) -> Option<openseat_store::model::Integration> {
        self.hub
            .runtime
            .block_on(self.hub.app.store.integration_by_name(name))
            .unwrap()
    }

    fn secret_of(&self, name: &str) -> String {
        let row = self.integration(name).expect("the integration");
        self.hub
            .app
            .integrations
            .client_secret(&row)
            .unwrap()
            .expose()
            .to_owned()
    }

    fn make_integration(&self, name: &str) {
        let reply = self.admin_api(
            "POST",
            "/api/v1/integrations",
            Some(&corp_git(name).to_string()),
        );
        assert_eq!(reply.status, 201, "{}", reply.text());
    }

    fn events_of(&self, kind: &str) -> Vec<Value> {
        let reply = self.admin_api(
            "GET",
            "/api/v1/events?since=1970-01-01T00:00:00Z&limit=200",
            None,
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == kind)
            .cloned()
            .collect()
    }
}

#[test]
fn an_integration_is_registered_by_a_strong_review_and_its_secret_is_never_shown_or_kept() {
    let w = world();
    let reply =
        w.prepare(json!({ "kind": "integration_create", "integration": corp_git("corp-git") }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert!(!reply.text().contains(SECRET), "{}", reply.text());
    let review = reply.json();
    assert_eq!(review["strength"], "strong");
    assert_eq!(
        review["object"],
        json!({ "kind": "integration", "name": "corp-git" })
    );
    assert!(review.get("space").is_none(), "{review}");
    let id = review["id"].as_str().unwrap().to_owned();
    assert!(
        w.integration("corp-git").is_none(),
        "preparing makes nothing"
    );
    // Stored sealed, the secret in no part of the row.
    let row = w.row(&id);
    assert!(!row.changes.contains(SECRET), "{}", row.changes);
    assert!(row.changes.contains("\"sealed\""), "{}", row.changes);
    // The words say what is registered and where it points, and never the secret.
    let page = w.page(&id);
    assert_eq!(page.status, 200, "{}", page.text());
    let text = page.text();
    assert!(text.contains("change the integration"), "{text}");
    assert!(text.contains("The integration corp-git is registered: template oauth2, kind user, client id hub-client, display name Corp Git."), "{text}");
    assert!(text.contains("https://git.example.test/token"), "{text}");
    assert!(text.contains("type the name of the integration"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
    // A wrong name burns nothing.
    assert_eq!(w.agree(&id, "corp-gi").status, 400);
    assert!(w.integration("corp-git").is_none());
    let done = w.agree(&id, "corp-git");
    assert_eq!(done.status, 303, "{}", done.text());
    assert!(!done.text().contains(SECRET));
    assert_eq!(
        w.secret_of("corp-git"),
        SECRET,
        "the sealed secret is the one given"
    );
    let made = w.admin_api("GET", "/api/v1/integrations/corp-git", None);
    assert_eq!(made.status, 200);
    assert!(!made.text().contains(SECRET), "{}", made.text());
    // As the person: the event names the administrator.
    let events = w.events_of("integration.created");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["actor"], "admin");
    assert_eq!(events[0]["detail"]["integration"], "corp-git");
    // Nothing of the secret is kept in the used review either.
    let row = w.row(&id);
    assert!(
        !row.changes.contains(SECRET) && !row.changes.contains("sealed"),
        "{}",
        row.changes
    );
    assert_eq!(row.outcome.as_deref(), Some("done"));
}

#[test]
fn an_integration_is_changed_by_a_review_that_shows_what_was_and_what_becomes() {
    let w = world();
    w.make_integration("corp-git");
    let before = w.integration("corp-git").unwrap();
    let id = w.prepared(json!({
        "kind": "integration_update", "name": "corp-git",
        "update": { "display_name": "Git", "client_secret": "NEWSECRET-2", "scopes": ["read", "write"] }
    }));
    let row = w.row(&id);
    assert!(!row.changes.contains("NEWSECRET-2"), "{}", row.changes);
    let text = w.page(&id).text();
    assert!(text.contains("changes from Corp Git to Git."), "{text}");
    assert!(
        text.contains("The client secret of the integration corp-git"),
        "{text}"
    );
    assert!(text.contains("change from read to read write."), "{text}");
    assert!(text.contains("must be made again"), "{text}");
    assert!(
        !text.contains("NEWSECRET-2") && !text.contains(SECRET),
        "{text}"
    );
    // Nothing is changed until it is agreed to.
    assert_eq!(w.integration("corp-git").unwrap().display_name, "Corp Git");
    assert_eq!(w.agree(&id, "corp-git").status, 303);
    let after = w.integration("corp-git").unwrap();
    assert_eq!(after.display_name, "Git");
    assert_eq!(after.scopes, ["read", "write"]);
    assert!(after.revision > before.revision);
    assert_eq!(w.secret_of("corp-git"), "NEWSECRET-2");
    let events = w.events_of("integration.updated");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["actor"], "admin");
    assert_eq!(events[0]["detail"]["reconnect_needed"], true);
}

#[test]
fn an_integration_is_deleted_by_a_review_that_says_what_goes_with_it() {
    let w = world();
    w.make_integration("corp-git");
    let id = w.prepared(json!({ "kind": "integration_delete", "name": "corp-git" }));
    let text = w.page(&id).text();
    assert!(
        text.contains("is deleted, with its 0 connection(s)"),
        "{text}"
    );
    assert!(
        text.contains("the Git sources of spaces through it"),
        "{text}"
    );
    assert!(w.integration("corp-git").is_some());
    assert_eq!(w.agree(&id, "corp-git").status, 303);
    assert!(w.integration("corp-git").is_none());
    let events = w.events_of("integration.removed");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["actor"], "admin");
}

#[test]
fn what_the_integration_routes_refuse_is_refused_when_the_review_is_prepared() {
    let w = world();
    w.make_integration("corp-git");
    let refused = |change: Value, why: &str| {
        let reply = w.prepare(change.clone());
        assert!(
            reply.status >= 400,
            "{why}: {change} was prepared: {}",
            reply.text()
        );
        assert!(!reply.text().contains("\"id\""), "{why}: {}", reply.text());
        assert!(!reply.text().contains(SECRET), "{why}: {}", reply.text());
        reply
    };
    let with = |edit: &dyn Fn(&mut Value)| {
        let mut body = corp_git("other");
        edit(&mut body);
        json!({ "kind": "integration_create", "integration": body })
    };
    let taken = refused(
        json!({ "kind": "integration_create", "integration": corp_git("corp-git") }),
        "name taken",
    );
    assert_eq!(code_of(&taken), "conflict.name_taken");
    refused(with(&|b| b["name"] = json!("Bad_Name")), "name invalid");
    refused(with(&|b| b["client_secret"] = json!("")), "empty secret");
    refused(with(&|b| b["client_id"] = json!("")), "empty client id");
    refused(
        with(&|b| {
            b.as_object_mut().unwrap().remove("token_url");
        }),
        "oauth2 needs a token address",
    );
    refused(
        with(&|b| b["token_url"] = json!("http://git.example.test/token")),
        "https only",
    );
    refused(
        with(&|b| b["token_url"] = json!("https://127.0.0.1/token")),
        "no private address",
    );
    refused(
        with(&|b| {
            let o = b.as_object_mut().unwrap();
            for k in ["authorize_url", "token_url", "userinfo_url"] {
                o.remove(k);
            }
            b["template"] = json!("github");
            b["kind"] = json!("service");
        }),
        "only an oauth2 integration may be a service",
    );
    refused(
        with(&|b| b["scopes"] = json!(["a b"])),
        "scope with a space",
    );
    refused(
        with(&|b| {
            b["template"] = json!("github");
        }),
        "github takes no addresses",
    );
    refused(with(&|b| b["password"] = json!("x")), "an unknown field");
    // Update.
    refused(
        json!({ "kind": "integration_update", "name": "nobody", "update": { "display_name": "x" } }),
        "no such integration",
    );
    refused(
        json!({ "kind": "integration_update", "name": "corp-git", "update": {} }),
        "nothing",
    );
    refused(
        json!({ "kind": "integration_update", "name": "corp-git", "update": { "display_name": "Corp Git" } }),
        "same name",
    );
    refused(
        json!({ "kind": "integration_update", "name": "corp-git", "update": { "scopes": ["read"] } }),
        "same scopes",
    );
    refused(
        json!({ "kind": "integration_update", "name": "corp-git", "update": { "display_name": "" } }),
        "empty display name",
    );
    refused(
        json!({ "kind": "integration_update", "name": "corp-git", "update": { "client_secret": "" } }),
        "empty secret",
    );
    refused(
        json!({ "kind": "integration_update", "name": "corp-git", "update": { "scopes": ["a\"b"] } }),
        "bad scope",
    );
    refused(
        json!({ "kind": "integration_update", "name": "corp-git", "update": { "client_id": "x" } }),
        "a field the route does not take",
    );
    refused(
        json!({ "kind": "integration_delete", "name": "nobody" }),
        "no such integration",
    );
    // Nothing was made, and nothing kept: no review waits.
    assert_eq!(w.integration("corp-git").unwrap().display_name, "Corp Git");
    assert!(w.integration("other").is_none());
}

#[test]
fn an_integration_changed_in_between_or_made_again_refuses_its_review() {
    let w = world();
    w.make_integration("corp-git");
    let changed = |id: &str, name: &str| {
        let failed = w.agree(id, name);
        assert_eq!(failed.status, 409, "{}", failed.text());
        // A review that ends in failure keeps no sealed secret.
        assert!(
            !w.row(id).changes.contains("sealed"),
            "{}",
            w.row(id).changes
        );
        assert!(
            failed.text().contains("changed after this review"),
            "{}",
            failed.text()
        );
        assert_eq!(
            w.row(id)
                .outcome
                .as_deref()
                .map(|o| o.split(' ').next().unwrap().to_owned()),
            Some("review.object_changed".into())
        );
    };
    // Updated meanwhile (its revision moved).
    let id = w.prepared(json!({
        "kind": "integration_update", "name": "corp-git", "update": { "display_name": "Git" }
    }));
    let reply = w.admin_api(
        "PATCH",
        "/api/v1/integrations/corp-git",
        Some(r#"{"display_name":"Other"}"#),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    changed(&id, "corp-git");
    assert_eq!(w.integration("corp-git").unwrap().display_name, "Other");
    // A delete of an integration that was made again under the name.
    let id = w.prepared(json!({ "kind": "integration_delete", "name": "corp-git" }));
    assert_eq!(
        w.admin_api("DELETE", "/api/v1/integrations/corp-git", None)
            .status,
        204
    );
    w.make_integration("corp-git");
    changed(&id, "corp-git");
    assert!(w.integration("corp-git").is_some());
    // A new name taken since.
    let id = w.prepared(json!({ "kind": "integration_create", "integration": corp_git("fresh") }));
    w.make_integration("fresh");
    changed(&id, "fresh");
    assert_eq!(w.secret_of("fresh"), SECRET);
    // A delete of one that is gone.
    let id = w.prepared(json!({ "kind": "integration_delete", "name": "fresh" }));
    assert_eq!(
        w.admin_api("DELETE", "/api/v1/integrations/fresh", None)
            .status,
        204
    );
    changed(&id, "fresh");
    // An update of one that is gone.
    let id = w.prepared(json!({
        "kind": "integration_update", "name": "corp-git", "update": { "display_name": "Git" }
    }));
    assert_eq!(
        w.admin_api("DELETE", "/api/v1/integrations/corp-git", None)
            .status,
        204
    );
    changed(&id, "corp-git");
}

#[test]
fn a_backend_is_stopped_and_opened_by_a_review_that_says_what_it_holds() {
    let w = world();
    let info = |w: &World| {
        let reply = w.admin_api("GET", "/api/v1/admin/backends", None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()[0].clone()
    };
    let name = info(&w)["name"].as_str().unwrap().to_owned();
    assert_eq!(info(&w)["state"], "open");
    assert_eq!(info(&w)["default"], true);
    // The default backend cannot be closed, as the route says; stopping is allowed.
    let reply = w.prepare(json!({ "kind": "backend_state", "name": name, "state": "closed" }));
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code_of(&reply), "backend.is_default");
    let id = w.prepared(json!({ "kind": "backend_state", "name": name, "state": "stopped" }));
    let review = w.row(&id);
    assert_eq!(review.space_name, name);
    let text = w.page(&id).text();
    assert!(
        text.contains(&format!("change the backend <strong>{name}</strong>")),
        "{text}"
    );
    assert!(text.contains("changes from open to stopped."), "{text}");
    assert!(text.contains("it is the default backend"), "{text}");
    assert!(
        text.contains("its instances and runs are stopped"),
        "{text}"
    );
    assert!(text.contains("type the name of the backend"), "{text}");
    assert_eq!(info(&w)["state"], "open", "preparing makes nothing");
    assert_eq!(w.agree(&id, &name).status, 303);
    assert_eq!(info(&w)["state"], "stopped");
    let events = w.events_of("backend.state_changed");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["actor"], "admin");
    assert_eq!(events[0]["detail"]["to"], "stopped");
    // Stopped again is allowed, as the route allows it: it stops again what
    // a stop that failed in part left running, and the words say so.
    let again = w.prepared(json!({ "kind": "backend_state", "name": name, "state": "stopped" }));
    let text = w.page(&again).text();
    assert!(
        text.contains("is stopped already; this stops again what still runs"),
        "{text}"
    );
    assert_eq!(w.agree(&again, &name).status, 303);
    assert_eq!(info(&w)["state"], "stopped");
    let id = w.prepared(json!({ "kind": "backend_state", "name": name, "state": "open" }));
    assert_eq!(w.agree(&id, &name).status, 303);
    assert_eq!(info(&w)["state"], "open");
    // Any other same state is refused.
    let reply = w.prepare(json!({ "kind": "backend_state", "name": name, "state": "open" }));
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.text().contains("already"), "{}", reply.text());
}

#[test]
fn what_the_backend_route_refuses_is_refused_when_the_review_is_prepared() {
    let w = world();
    let name = w.admin_api("GET", "/api/v1/admin/backends", None).json()[0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    for (change, status) in [
        (
            json!({ "kind": "backend_state", "name": "nowhere", "state": "stopped" }),
            404,
        ),
        (
            json!({ "kind": "backend_state", "name": name, "state": "missing" }),
            400,
        ),
        (
            json!({ "kind": "backend_state", "name": name, "state": "unknown" }),
            400,
        ),
        (
            json!({ "kind": "backend_state", "name": name, "state": "open" }),
            400,
        ),
    ] {
        let reply = w.prepare(change.clone());
        assert!(
            reply.status == status || (status == 404 && reply.status >= 400),
            "{change}: {}",
            reply.text()
        );
        assert!(
            !reply.text().contains("\"id\""),
            "{change}: {}",
            reply.text()
        );
    }
}

#[test]
fn a_backend_changed_in_between_refuses_its_review() {
    let w = world();
    let name = w.admin_api("GET", "/api/v1/admin/backends", None).json()[0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = w.prepared(json!({ "kind": "backend_state", "name": name, "state": "stopped" }));
    // Another administrator stops it, and opens it again: the same state,
    // another revision of its record.
    for state in ["stopped", "open"] {
        let reply = w.admin_api(
            "POST",
            &format!("/api/v1/admin/backends/{name}/state"),
            Some(&json!({ "state": state }).to_string()),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
    }
    let failed = w.agree(&id, &name);
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert!(
        failed.text().contains("changed after this review"),
        "{}",
        failed.text()
    );
    let state = w.admin_api("GET", "/api/v1/admin/backends", None).json()[0]["state"].clone();
    assert_eq!(state, "open", "nothing was made");
}

#[test]
fn the_new_reviews_are_for_an_administrator_with_a_fresh_sign_in_and_for_nobody_else() {
    let w = world();
    w.make_integration("corp-git");
    let _ = w.hub.person("lee", "publisher");
    let lee = token_of(&w.hub, &w.hub.cookie_of("lee"), "lee-1");
    let changes = [
        json!({ "kind": "integration_create", "integration": corp_git("late") }),
        json!({ "kind": "integration_update", "name": "corp-git", "update": { "display_name": "G" } }),
        json!({ "kind": "integration_delete", "name": "corp-git" }),
        json!({ "kind": "backend_state", "name": "default", "state": "stopped" }),
    ];
    for (n, change) in changes.iter().enumerate() {
        let body = json!({ "changes": [change.clone()], "return_to": "/" });
        // A publisher is refused by the role.
        let reply = call(&w.hub, "POST", "/api/v1/reviews", &lee, Some(&body));
        assert_eq!(reply.status, 403, "{change}: {}", reply.text());
        assert_eq!(code_of(&reply), "auth.forbidden");
        // An administrator who signed in 16 minutes ago, or by no proof, is
        // asked to sign in afresh.
        for (mark, age) in [
            ((b'a' + 2 * n as u8) as char, Some(16 * MINUTE)),
            ((b'b' + 2 * n as u8) as char, None),
        ] {
            let cookie = cookie_aged(&w.hub, "admin", mark, age);
            let token = token_of(&w.hub, &cookie, &format!("t-{mark}"));
            let reply = call(&w.hub, "POST", "/api/v1/reviews", &token, Some(&body));
            assert_eq!(reply.status, 403, "{change}: {}", reply.text());
            assert_eq!(code_of(&reply), "auth.fresh_signin_required");
        }
        // A token of the person's own makes no review.
        let reply = w.hub.api(
            "POST",
            "/api/v1/reviews",
            Some(&w.hub.admin),
            Some(&body.to_string()),
        );
        assert_eq!(code_of(&reply), "auth.review_required");
        // With a space, or with another change beside it, no review is made.
        let with_space =
            json!({ "space": "report", "changes": [change.clone()], "return_to": "/" });
        assert!(
            call(
                &w.hub,
                "POST",
                "/api/v1/reviews",
                &w.token,
                Some(&with_space)
            )
            .status
                >= 400
        );
        let two = json!({
            "changes": [change.clone(), { "kind": "user_enable", "name": "lee" }], "return_to": "/"
        });
        assert!(call(&w.hub, "POST", "/api/v1/reviews", &w.token, Some(&two)).status >= 400);
    }
    // The routes themselves stay refused to the dashboard's token.
    for (method, path) in [
        ("POST", "/api/v1/integrations"),
        ("PATCH", "/api/v1/integrations/corp-git"),
        ("DELETE", "/api/v1/integrations/corp-git"),
        ("POST", "/api/v1/admin/backends/default/state"),
    ] {
        let reply = call(&w.hub, method, path, &w.token, Some(&json!({})));
        assert_eq!(code_of(&reply), "auth.review_required", "{method} {path}");
    }
    assert!(w.integration("late").is_none());
    assert!(w.integration("corp-git").is_some());
}

#[test]
fn the_words_of_an_integration_make_free_text_visible() {
    let w = world();
    let mut body = corp_git("bidi");
    body["display_name"] = json!("Git\u{202e}gnp");
    body["client_id"] = json!("id\u{202e}x");
    let reply = w.prepare(json!({ "kind": "integration_create", "integration": body }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let text = w.page(&id).text();
    assert!(!text.contains('\u{202e}'), "{text}");
    assert!(text.contains("202e"), "{text}");
}

#[test]
fn a_review_that_expires_keeps_no_sealed_secret() {
    let w = world();
    w.make_integration("corp-git");
    let create =
        w.prepared(json!({ "kind": "integration_create", "integration": corp_git("late") }));
    let update = w.prepared(json!({
        "kind": "integration_update", "name": "corp-git", "update": { "client_secret": "NEWSECRET-3" }
    }));
    for id in [&create, &update] {
        assert!(
            w.row(id).changes.contains("sealed"),
            "{}",
            w.row(id).changes
        );
    }
    let later = w.hub.app.now() + 2 * 3_600_000;
    w.hub
        .runtime
        .block_on(w.hub.app.store.empty_expired_reviews(later))
        .unwrap();
    for id in [&create, &update] {
        let changes = w.row(id).changes;
        assert!(
            !changes.contains("sealed") && !changes.contains("NEWSECRET-3"),
            "{changes}"
        );
    }
}

#[test]
fn the_delete_of_an_integration_names_its_spaces_and_is_refused_if_they_changed() {
    use openseat_store::model::Attachment;
    use openseat_store::repo::{IntegrationRepo as _, SpaceRepo as _};
    use openseat_types::api::hub_socket::AttachedAs;
    use openseat_types::project::Visibility;
    let w = world();
    w.make_integration("corp-git");
    let integration = w.integration("corp-git").unwrap();
    let admin = w.user("admin").unwrap();
    let attach = |space: &str| {
        let id = match w
            .hub
            .runtime
            .block_on(w.hub.app.store.space_by_name(space))
            .unwrap()
        {
            Some(s) => s.id,
            None => w.hub.add_space(
                space,
                "admin",
                Visibility::Private,
                None,
                "static",
                plain_hub::T0 + 1,
            ),
        };
        w.hub
            .runtime
            .block_on(w.hub.app.store.put_attachment(&Attachment {
                space_id: id,
                integration_id: integration.id,
                attached_as: AttachedAs::Viewer,
                attached_by: admin.id,
                attached_at: 1,
            }))
            .unwrap();
    };
    attach("report");
    let id = w.prepared(json!({ "kind": "integration_delete", "name": "corp-git" }));
    let text = w.page(&id).text();
    assert!(text.contains("the spaces report"), "{text}");
    assert!(w.row(&id).changes.contains("report"));
    // Another space is attached before the agreement: the set changed.
    attach("notes");
    let failed = w.agree(&id, "corp-git");
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert!(
        failed.text().contains("changed after this review"),
        "{}",
        failed.text()
    );
    assert!(w.integration("corp-git").is_some(), "nothing was deleted");
    // Prepared again, the words name both, and the delete is made.
    let again = w.prepared(json!({ "kind": "integration_delete", "name": "corp-git" }));
    assert!(w.page(&again).text().contains("the spaces notes, report"));
    assert_eq!(w.agree(&again, "corp-git").status, 303);
    assert!(w.integration("corp-git").is_none());
}

#[test]
fn an_administrator_demoted_or_disabled_before_agreeing_makes_none_of_the_integration_or_backend_changes()
 {
    let w = world();
    w.make_integration("corp-git");
    let backend = w.admin_api("GET", "/api/v1/admin/backends", None).json()[0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let changes = [
        (
            json!({ "kind": "integration_create", "integration": corp_git("late") }),
            "late".to_owned(),
        ),
        (
            json!({ "kind": "integration_update", "name": "corp-git", "update": { "display_name": "G" } }),
            "corp-git".to_owned(),
        ),
        (
            json!({ "kind": "integration_delete", "name": "corp-git" }),
            "corp-git".to_owned(),
        ),
        (
            json!({ "kind": "backend_state", "name": backend, "state": "stopped" }),
            backend.clone(),
        ),
    ];
    for (n, (change, confirm)) in changes.iter().enumerate() {
        for (who, how) in [
            (format!("boss{n}"), json!({ "role": "viewer" })),
            (format!("chief{n}"), json!({ "disabled": true })),
        ] {
            let _ = w.hub.person(&who, "admin");
            let cookie = w.hub.cookie_of(&who);
            let token = token_of(&w.hub, &cookie, &format!("{who}-1"));
            let body = json!({ "changes": [change.clone()], "return_to": "/" });
            let made = call(&w.hub, "POST", "/api/v1/reviews", &token, Some(&body));
            assert_eq!(made.status, 201, "{}", made.text());
            let id = made.json()["id"].as_str().unwrap().to_owned();
            let revision = w.user(&who).unwrap().revision.to_string();
            let patched = common::http(
                w.hub.port,
                "PATCH",
                &w.hub.host(),
                &format!("/api/v1/users/{who}"),
                &[
                    ("Authorization", &format!("Bearer {}", w.hub.admin)),
                    ("Content-Type", "application/json"),
                    ("If-Match", &revision),
                ],
                Some(how.to_string().as_bytes()),
            );
            assert_eq!(patched.status, 200, "{}", patched.text());
            let reply = agree(&w.hub, &cookie, &id, PASSWORD, confirm);
            if who.starts_with("boss") {
                assert_eq!(reply.status, 403, "{who}: {}", reply.text());
            } else {
                assert_eq!(reply.status, 303, "{who}: {}", reply.text());
            }
            // Nothing was made.
            assert!(w.integration("late").is_none(), "{who} made late");
            assert_eq!(
                w.integration("corp-git").unwrap().display_name,
                "Corp Git",
                "{who}"
            );
            let state =
                w.admin_api("GET", "/api/v1/admin/backends", None).json()[0]["state"].clone();
            assert_eq!(state, "open", "{who} changed the backend");
        }
    }
}

// ---- DB-38: a node is drained by a review ----------------------------------

impl World {
    fn on_sqlite(&self) -> bool {
        self.hub.app.store.kind() == openseat_store::DatabaseKind::Sqlite
    }

    /// Makes a second member of the cluster named `name`, active, beside the
    /// Hub's own (a database of the cluster is needed). Its id.
    fn join_node(&self, name: &str) -> String {
        self.join_node_as(name, true)
    }

    /// As `join_node`; with `activate` false the member stays `joining`.
    fn join_node_as(&self, name: &str, activate: bool) -> String {
        use openseat_store::model::{HostMark, JoinRule, Joined, NewMember, NodeId, Release};
        use openseat_store::repo::MemberRepo;
        let store = &self.hub.app.store;
        let me = self.hub.app.holding.member().expect("the Hub is a member");
        self.hub.runtime.block_on(async {
            let id = NodeId::new();
            let joined = store
                .join_member(
                    &NewMember {
                        id: id.clone(),
                        name: name.to_owned(),
                        release: Release {
                            text: "test".to_owned(),
                            serial: openseat_types::release::SERIAL,
                        },
                        platform: "test".to_owned(),
                        fingerprints: std::collections::BTreeMap::new(),
                        host: HostMark {
                            boot_id: format!("boot-of-{name}"),
                            lock_dev: 1,
                            lock_ino: 2,
                            pid: 4242,
                            process_started: 1,
                        },
                        proof: "test".to_owned(),
                    },
                    &JoinRule {
                        node_timeout: std::time::Duration::from_secs(30),
                        succeeds: None,
                    },
                )
                .await
                .unwrap();
            assert!(matches!(joined, Joined::Member(_)), "{joined:?}");
            if activate {
                let admin = store.user_by_name("admin").await.unwrap().unwrap();
                store.confirm_several_nodes(admin.id).await.unwrap();
                store.witness_member(&id, &me.id()).await.unwrap();
                store.activate_member(&id).await.unwrap();
            }
            id.as_str().to_owned()
        })
    }

    fn node(&self, name: &str) -> Value {
        let reply = self.admin_api("GET", "/api/v1/admin/nodes", None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["name"] == name)
            .unwrap_or_else(|| panic!("no node {name}: {}", reply.text()))
            .clone()
    }

    fn own_node(&self) -> String {
        self.hub
            .app
            .holding
            .member()
            .expect("the Hub is a member")
            .name()
            .to_owned()
    }
}

#[test]
fn a_node_is_drained_by_a_review_that_says_what_draining_does() {
    let w = world();
    if w.on_sqlite() {
        return;
    }
    let _ = w.join_node("node-b");
    assert_eq!(w.node("node-b")["state"], "active");
    // With a deadline.
    let id = w.prepared(json!({ "kind": "node_drain", "name": "node-b", "deadline": "30m" }));
    assert_eq!(w.row(&id).space_name, "node-b");
    let text = w.page(&id).text();
    assert!(
        text.contains("change the node <strong>node-b</strong>"),
        "{text}"
    );
    assert!(
        text.contains("The node node-b is drained: it leaves the balancer, its instances end as others take their place, and no new work starts there."),
        "{text}"
    );
    assert!(text.contains("1 other node(s) are active now"), "{text}");
    assert!(
        text.contains("What is still running on it 30m after you agree is stopped."),
        "{text}"
    );
    assert!(text.contains("There is no way back"), "{text}");
    assert!(text.contains("type the name of the node"), "{text}");
    assert_eq!(
        w.node("node-b")["state"],
        "active",
        "preparing makes nothing"
    );
    assert_eq!(w.agree(&id, "node-b").status, 303);
    let node = w.node("node-b");
    assert_eq!(node["state"], "draining", "{node}");
    assert!(node["drained_at"].is_string(), "{node}");
    assert!(node["drain_deadline"].is_string(), "{node}");
    assert_eq!(w.events_of("node.draining").len(), 1);
    // The review is used up.
    assert_eq!(w.agree(&id, "node-b").status, 409);
}

#[test]
fn a_drain_without_a_deadline_says_so_and_sets_none() {
    let w = world();
    if w.on_sqlite() {
        return;
    }
    let _ = w.join_node("node-b");
    let id = w.prepared(json!({ "kind": "node_drain", "name": "node-b" }));
    let text = w.page(&id).text();
    assert!(text.contains("There is no deadline"), "{text}");
    assert_eq!(w.agree(&id, "node-b").status, 303);
    let node = w.node("node-b");
    assert_eq!(node["state"], "draining", "{node}");
    assert!(node.get("drain_deadline").is_none(), "{node}");
    // A deadline that is no duration is no review.
    let reply = w.prepare(json!({ "kind": "node_drain", "name": "node-b", "deadline": "soon" }));
    assert_eq!(reply.status, 400, "{}", reply.text());
}

#[test]
fn what_the_drain_route_refuses_is_refused_when_the_review_is_prepared() {
    let w = world();
    let own = w.own_node();
    if w.on_sqlite() {
        // One node and no cluster: the route's own words.
        let reply = w.prepare(json!({ "kind": "node_drain", "name": own }));
        assert_eq!(reply.status, 409, "{}", reply.text());
        assert_eq!(code_of(&reply), "node.not_drainable");
        assert!(reply.text().contains("SQLite"), "{}", reply.text());
        return;
    }
    let route = |name: &str| {
        w.admin_api(
            "POST",
            &format!("/api/v1/admin/nodes/{name}/drain"),
            Some("{}"),
        )
    };
    // A name that is no member.
    let reply = w.prepare(json!({ "kind": "node_drain", "name": "nowhere" }));
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert_eq!(code_of(&reply), route("nowhere").json()["code"]);
    // The last active member: the route's words, the route's code.
    let reply = w.prepare(json!({ "kind": "node_drain", "name": own }));
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code_of(&reply), "node.not_drainable");
    let api = route(&own);
    assert_eq!(api.status, 409, "{}", api.text());
    assert_eq!(reply.json()["message"], api.json()["message"]);
    assert!(
        reply.text().contains("the only active node"),
        "{}",
        reply.text()
    );
    // A node that drains already is not drained again.
    let _ = w.join_node("node-b");
    assert_eq!(route("node-b").status, 200);
    let reply = w.prepare(json!({ "kind": "node_drain", "name": "node-b" }));
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code_of(&reply), "node.not_drainable");
    assert!(
        reply.text().contains("drains already since "),
        "{}",
        reply.text()
    );
    assert!(!reply.text().contains("\"id\""), "{}", reply.text());
    // A node that is not active yet is refused as the route refuses it.
    let _ = w.join_node_as("node-j", false);
    let reply = w.prepare(json!({ "kind": "node_drain", "name": "node-j" }));
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code_of(&reply), "node.not_drainable");
    assert!(reply.text().contains("is not active"), "{}", reply.text());
    assert_eq!(reply.json()["message"], route("node-j").json()["message"]);
    // A node that ended has no member that runs.
    let ended = w.join_node("node-c");
    w.hub.runtime.block_on(async {
        use openseat_store::repo::MemberRepo;
        assert!(
            w.hub
                .app
                .store
                .leave_member(&openseat_store::model::NodeId(ended), false)
                .await
                .unwrap()
        );
    });
    let reply = w.prepare(json!({ "kind": "node_drain", "name": "node-c" }));
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code_of(&reply), "node.not_drainable");
    assert_eq!(reply.json()["message"], route("node-c").json()["message"]);
}

#[test]
fn a_node_that_drained_or_became_the_last_active_in_between_refuses_its_review() {
    let w = world();
    if w.on_sqlite() {
        return;
    }
    let own = w.own_node();
    let _ = w.join_node("node-b");
    let route = |name: &str| {
        w.admin_api(
            "POST",
            &format!("/api/v1/admin/nodes/{name}/drain"),
            Some(&json!({ "deadline": "1h" }).to_string()),
        )
    };
    // Another administrator drains it first: the review makes nothing and
    // the deadline of that drain stays.
    let id = w.prepared(json!({ "kind": "node_drain", "name": "node-b", "deadline": "5m" }));
    let first = route("node-b");
    assert_eq!(first.status, 200, "{}", first.text());
    let failed = w.agree(&id, "node-b");
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert!(
        failed.text().contains("changed after this review"),
        "{}",
        failed.text()
    );
    assert_eq!(
        w.node("node-b")["drain_deadline"],
        first.json()["drain_deadline"]
    );
    // The other node is drained meanwhile, and the node of the review is
    // the last that is active: the route's refusal, in its words.
    let w2 = world();
    let own2 = w2.own_node();
    let _ = w2.join_node("node-d");
    let id = w2.prepared(json!({ "kind": "node_drain", "name": "node-d" }));
    let drained = w2.admin_api(
        "POST",
        &format!("/api/v1/admin/nodes/{own2}/drain"),
        Some("{}"),
    );
    assert_eq!(drained.status, 200, "{}", drained.text());
    let failed = w2.agree(&id, "node-d");
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert!(
        failed.text().contains("the only active node"),
        "{}",
        failed.text()
    );
    assert_eq!(w2.node("node-d")["state"], "active");
    let _ = own;
}

#[test]
fn the_drain_review_is_for_an_administrator_with_a_fresh_sign_in_and_for_nobody_else() {
    let w = world();
    let _ = w.hub.person("lee", "publisher");
    let lee = token_of(&w.hub, &w.hub.cookie_of("lee"), "lee-1");
    let change = json!({ "kind": "node_drain", "name": "node-b" });
    let body = json!({ "changes": [change.clone()], "return_to": "/" });
    let reply = call(&w.hub, "POST", "/api/v1/reviews", &lee, Some(&body));
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code_of(&reply), "auth.forbidden");
    for (mark, age) in [('a', Some(16 * MINUTE)), ('b', None)] {
        let cookie = cookie_aged(&w.hub, "admin", mark, age);
        let token = token_of(&w.hub, &cookie, &format!("t-{mark}"));
        let reply = call(&w.hub, "POST", "/api/v1/reviews", &token, Some(&body));
        assert_eq!(reply.status, 403, "{}", reply.text());
        assert_eq!(code_of(&reply), "auth.fresh_signin_required");
    }
    // A token of the person's own makes no review, and the route stays
    // refused to the dashboard's token.
    let reply = w.hub.api(
        "POST",
        "/api/v1/reviews",
        Some(&w.hub.admin),
        Some(&body.to_string()),
    );
    assert_eq!(code_of(&reply), "auth.review_required");
    let reply = call(
        &w.hub,
        "POST",
        "/api/v1/admin/nodes/node-b/drain",
        &w.token,
        Some(&json!({})),
    );
    assert_eq!(code_of(&reply), "auth.review_required");
}

#[test]
fn an_administrator_demoted_or_disabled_before_agreeing_drains_nothing() {
    let w = world();
    if w.on_sqlite() {
        return;
    }
    let _ = w.join_node("node-b");
    for (who, how) in [
        ("boss", json!({ "role": "viewer" })),
        ("chief", json!({ "disabled": true })),
    ] {
        let _ = w.hub.person(who, "admin");
        let cookie = w.hub.cookie_of(who);
        let token = token_of(&w.hub, &cookie, &format!("{who}-1"));
        let body = json!({
            "changes": [{ "kind": "node_drain", "name": "node-b" }], "return_to": "/"
        });
        let made = call(&w.hub, "POST", "/api/v1/reviews", &token, Some(&body));
        assert_eq!(made.status, 201, "{}", made.text());
        let id = made.json()["id"].as_str().unwrap().to_owned();
        let revision = w.user(who).unwrap().revision.to_string();
        let patched = common::http(
            w.hub.port,
            "PATCH",
            &w.hub.host(),
            &format!("/api/v1/users/{who}"),
            &[
                ("Authorization", &format!("Bearer {}", w.hub.admin)),
                ("Content-Type", "application/json"),
                ("If-Match", &revision),
            ],
            Some(how.to_string().as_bytes()),
        );
        assert_eq!(patched.status, 200, "{}", patched.text());
        let reply = agree(&w.hub, &cookie, &id, PASSWORD, "node-b");
        if who == "boss" {
            assert_eq!(reply.status, 403, "{who}: {}", reply.text());
        } else {
            assert_eq!(reply.status, 303, "{who}: {}", reply.text());
        }
        assert_eq!(w.node("node-b")["state"], "active", "{who} drained it");
    }
}

#[test]
fn another_start_of_the_node_since_refuses_the_review_and_drains_nothing() {
    let w = world();
    if w.on_sqlite() {
        return;
    }
    let old = w.join_node("node-b");
    let id = w.prepared(json!({ "kind": "node_drain", "name": "node-b" }));
    // The start the review noted ends, and the node starts again under the
    // same name: another member, active.
    w.hub.runtime.block_on(async {
        use openseat_store::repo::MemberRepo;
        assert!(
            w.hub
                .app
                .store
                .leave_member(&openseat_store::model::NodeId(old.clone()), false)
                .await
                .unwrap()
        );
    });
    let new = w.join_node("node-b");
    assert_ne!(old, new);
    let failed = w.agree(&id, "node-b");
    assert_eq!(failed.status, 409, "{}", failed.text());
    assert!(
        failed.text().contains("changed after this review"),
        "{}",
        failed.text()
    );
    let nodes = w.admin_api("GET", "/api/v1/admin/nodes", None).json();
    let running: Vec<&Value> = nodes["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["name"] == "node-b" && n["state"] != "left")
        .collect();
    assert_eq!(running.len(), 1, "{nodes}");
    assert_eq!(running[0]["id"], new.as_str());
    assert_eq!(running[0]["state"], "active", "{nodes}");
}

#[test]
fn the_versions_a_node_cannot_start_are_listed_with_space_number_and_what_is_not_understood() {
    use openseat_store::conformance::{bundle, version};
    use openseat_store::repo::{DeploymentRepo, MemberRepo, SpaceRepo};
    use openseat_types::project::Visibility;
    let w = world();
    if w.on_sqlite() {
        return;
    }
    let node = w.join_node("node-b");
    let space_id = w
        .hub
        .add_space("docs", "admin", Visibility::Private, None, "", 1);
    let (ordinary, odd) = w.hub.runtime.block_on(async {
        let store = &w.hub.app.store;
        let space = store.space(space_id).await.unwrap().unwrap();
        let bundle = bundle(&space, &"a".repeat(64));
        store.insert_bundle(&bundle).await.unwrap();
        let one = version(&bundle);
        let two = version(&bundle);
        store.insert_version(&one).await.unwrap();
        store.insert_version(&two).await.unwrap();
        // The next release wrote the second one's plan.
        let table = std::fs::read_to_string(
            w.hub
                .dir
                .path()
                .join(openseat_store::testing_postgres::TABLE_FILE),
        )
        .unwrap();
        let schema = table
            .lines()
            .find_map(|l| l.strip_prefix("schema = \""))
            .and_then(|l| l.strip_suffix('"'))
            .expect("the schema of the test database");
        let server = openseat_store::testing_postgres::server().unwrap();
        let mut conn = server
            .admin(openseat_store::testing_postgres::DATABASE)
            .await;
        sqlx::query(&format!(
            "UPDATE \"{schema}\".versions SET plan = '{{\"kind\":\"from_the_next_release\"}}' \
             WHERE id = '{}'",
            two.id
        ))
        .execute(&mut conn)
        .await
        .unwrap();
        let published = json!({
            "storage": "answers",
            "can_start": true,
            "unavailable": [one.id.to_string(), two.id.to_string()],
        })
        .to_string();
        store
            .beat(&openseat_store::model::NodeId(node), Some(&published))
            .await
            .unwrap();
        (one.id.to_string(), two.id.to_string())
    });
    let listed = w.node("node-b");
    let items = listed["unavailable_versions"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{listed}");
    let by = |id: &str| items.iter().find(|v| v["version_id"] == id).unwrap();
    let (one, two) = (by(&ordinary), by(&odd));
    assert_eq!(one["space"], "docs", "{listed}");
    assert_eq!(one["number"], 1, "{listed}");
    assert!(one.get("not_understood").is_none(), "{listed}");
    assert_eq!(two["space"], "docs", "{listed}");
    assert_eq!(two["number"], 2, "{listed}");
    assert_eq!(two["not_understood"], "plan", "{listed}");
    // A node that published none lists none.
    assert!(w.node(&w.own_node()).get("unavailable_versions").is_none());
}

// ------------------------------------------ one permission for each change

impl World {
    /// A role made through the API.
    fn make_role(&self, body: &Value) {
        let made = self.admin_api("POST", "/api/v1/roles", Some(&body.to_string()));
        assert_eq!(made.status, 201, "{}", made.text());
    }

    /// The role `account-manager` of the plan.
    fn make_account_manager(&self) {
        self.make_role(&json!({
            "kind": "server", "name": "account-manager",
            "permissions": ["server.spaces.create", "server.users.read", "server.users.manage"],
            "reach": "*"
        }));
    }

    /// The account's role changed by the administrator, through the API.
    fn give_role(&self, name: &str, role: &str) {
        let revision = self.user(name).unwrap().revision.to_string();
        let reply = common::http(
            self.hub.port,
            "PATCH",
            &self.hub.host(),
            &format!("/api/v1/users/{name}"),
            &[
                ("Authorization", &format!("Bearer {}", self.hub.admin)),
                ("Content-Type", "application/json"),
                ("If-Match", &revision),
            ],
            Some(json!({ "role": role }).to_string().as_bytes()),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
    }

    /// A review of one change by the dashboard token of another account.
    fn prepare_by(&self, token: &str, change: &Value) -> Reply {
        let body = json!({ "changes": [change], "return_to": "/" });
        call(&self.hub, "POST", "/api/v1/reviews", token, Some(&body))
    }
}

#[test]
fn an_account_manager_prepares_changes_of_accounts_and_of_nothing_else() {
    let w = world();
    w.make_account_manager();
    let _ = w.hub.person("mgr", "viewer");
    w.give_role("mgr", "account-manager");
    let cookie = w.hub.cookie_of("mgr");
    let mgr = token_of(&w.hub, &cookie, "mgr-1");
    let create = |name: &str| json!({ "kind": "user_create", "name": name, "role": "viewer" });

    let made = w.prepare_by(&mgr, &create("dora"));
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    let done = agree(&w.hub, &cookie, &id, PASSWORD, "dora");
    assert_eq!(done.status, 200, "{}", done.text());
    assert_eq!(
        w.user("dora").unwrap().role,
        openseat_store::model::ServerRole::Viewer
    );

    for (change, perm) in [
        (
            json!({ "kind": "group_create", "name": "crew", "members": [] }),
            "server.groups.manage",
        ),
        (
            json!({ "kind": "integration_create", "integration": corp_git("late") }),
            "server.integrations.manage",
        ),
        (
            json!({ "kind": "backend_state", "name": "default", "state": "stopped" }),
            "server.backends.manage",
        ),
        (
            json!({ "kind": "node_drain", "name": "n" }),
            "server.nodes.manage",
        ),
    ] {
        let reply = w.prepare_by(&mgr, &change);
        assert_eq!(reply.status, 403, "{change}: {}", reply.text());
        assert_eq!(code_of(&reply), "auth.forbidden", "{change}");
        assert!(reply.text().contains(perm), "{change}: {}", reply.text());
    }

    // The sign-in is as fresh as an administrator's.
    let stale = cookie_aged(&w.hub, "mgr", 'm', Some(16 * MINUTE));
    let reply = w.prepare_by(&token_of(&w.hub, &stale, "mgr-2"), &create("emil"));
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code_of(&reply), "auth.fresh_signin_required");
    // And a viewer manages no account.
    let _ = w.hub.person("vwr", "viewer");
    let vwr = token_of(&w.hub, &w.hub.cookie_of("vwr"), "vwr-1");
    let reply = w.prepare_by(&vwr, &create("emil"));
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code_of(&reply), "auth.forbidden");
    assert!(
        reply.text().contains("server.users.manage"),
        "{}",
        reply.text()
    );
    assert!(w.user("emil").is_none());
    assert!(w.group_members("crew").is_none());
}

#[test]
fn a_manager_who_lost_the_permission_before_agreeing_makes_nothing() {
    let w = world();
    w.make_role(&json!({
        "kind": "server", "name": "operator",
        "permissions": [
            "server.spaces.create", "server.users.read", "server.users.manage",
            "server.groups.read", "server.groups.manage", "server.status.read",
            "server.backends.manage", "server.nodes.manage"
        ],
        "reach": "*"
    }));
    let _ = w.hub.person("mgr", "viewer");
    let backend = || w.admin_api("GET", "/api/v1/admin/backends", None).json()[0].clone();
    let backend_name = backend()["name"].as_str().unwrap().to_owned();
    let mut changes = vec![
        (
            json!({ "kind": "user_create", "name": "late", "role": "viewer" }),
            "late",
            "server.users.manage",
        ),
        (
            json!({ "kind": "group_create", "name": "crew", "members": [] }),
            "crew",
            "server.groups.manage",
        ),
        (
            json!({ "kind": "backend_state", "name": backend_name, "state": "stopped" }),
            backend_name.as_str(),
            "server.backends.manage",
        ),
    ];
    if !w.on_sqlite() {
        w.join_node("n2");
        changes.push((
            json!({ "kind": "node_drain", "name": "n2" }),
            "n2",
            "server.nodes.manage",
        ));
    }
    for (n, (change, name, perm)) in changes.iter().enumerate() {
        w.give_role("mgr", "operator");
        let cookie = w.hub.cookie_of("mgr");
        let token = token_of(&w.hub, &cookie, &format!("mgr-{n}"));
        let made = w.prepare_by(&token, change);
        assert_eq!(made.status, 201, "{change}: {}", made.text());
        let id = made.json()["id"].as_str().unwrap().to_owned();
        w.give_role("mgr", "viewer");
        let failed = agree(&w.hub, &cookie, &id, PASSWORD, name);
        assert_eq!(failed.status, 403, "{change}: {}", failed.text());
        assert!(failed.text().contains(perm), "{change}: {}", failed.text());
        assert_eq!(
            w.row(&id)
                .outcome
                .as_deref()
                .map(|o| o.split(' ').next().unwrap().to_owned()),
            Some("auth.forbidden".into()),
            "{change}"
        );
    }
    assert!(w.user("late").is_none());
    assert!(w.group_members("crew").is_none());
    assert_eq!(backend()["state"], "open");
    if !w.on_sqlite() {
        assert_eq!(w.node("n2")["state"], "active");
    }
}
