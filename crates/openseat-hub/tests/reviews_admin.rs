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

    /// The review as the dashboard reads it.
    fn read(&self, id: &str) -> Value {
        let path = format!("/api/v1/reviews/{id}");
        let reply = call(&self.hub, "GET", &path, &self.token, None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    }

    /// A review whose changes are gone still says what it was of.
    fn still_of(&self, id: &str, state: &str, kind: &str, name: &str) {
        assert_eq!(self.row(id).changes, "[]");
        let review = self.read(id);
        assert_eq!(review["state"], state, "{review}");
        assert_eq!(review["object"], json!({ "kind": kind, "name": name }));
        assert!(review.get("space").is_none(), "{review}");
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
fn a_review_of_the_administration_that_ended_says_what_it_was_of() {
    let w = world();
    let backend = w.admin_api("GET", "/api/v1/admin/backends", None).json()[0]["name"].clone();
    let backend = backend.as_str().unwrap();
    // `dora.k` is no name that a space can have, and `staff` is one.
    for (change, status, kind, name) in [
        (
            json!({"kind": "user_create", "name": "dora.k", "role": "viewer"}),
            200,
            "user",
            "dora.k",
        ),
        (
            json!({"kind": "group_create", "name": "staff", "members": ["dora.k"]}),
            303,
            "group",
            "staff",
        ),
        (
            json!({"kind": "integration_create", "integration": corp_git("corp-git")}),
            303,
            "integration",
            "corp-git",
        ),
        (
            json!({"kind": "backend_state", "name": backend, "state": "stopped"}),
            303,
            "backend",
            backend,
        ),
        (
            json!({"kind": "role_create", "role": {"kind": "space", "name": "deployer",
                "description": "Deploys.", "permissions": DEPLOYER}}),
            303,
            "role",
            "deployer",
        ),
    ] {
        let id = w.prepared(change);
        let done = w.agree(&id, name);
        assert_eq!(done.status, status, "{kind}: {}", done.text());
        w.still_of(&id, "done", kind, name);
    }

    // One that failed.
    let id = w.prepared(json!({"kind": "group_delete", "name": "staff"}));
    let gone = w.prepared(json!({"kind": "group_delete", "name": "staff"}));
    assert_eq!(w.agree(&gone, "staff").status, 303);
    assert_eq!(w.agree(&id, "staff").status, 409);
    w.still_of(&id, "failed", "group", "staff");

    // One that a Hub stopped in the middle of, once a Hub starts.
    let id = w.prepared(json!({"kind": "user_disable", "name": "dora.k"}));
    let (store, session) = (&w.hub.app.store, w.row(&id).session_id);
    w.hub.runtime.block_on(async {
        let used = store.use_review(&id, session, w.hub.app.now()).await;
        assert!(used.unwrap().is_some());
        store.empty_running_reviews().await.unwrap();
    });
    w.still_of(&id, "running", "user", "dora.k");

    // One that ran out.
    let id = w.prepared(json!({"kind": "user_disable", "name": "dora.k"}));
    let mut late = w.row(&id);
    late.id = "ran-out".to_owned();
    late.expires_at = w.hub.app.now() - 1;
    let mut old = w.row(&id);
    w.hub.runtime.block_on(async {
        let now = w.hub.app.now();
        assert!(store.insert_review(&late, 99, now).await.unwrap());
        store.empty_expired_reviews(now).await.unwrap();
    });
    w.still_of("ran-out", "expired", "user", "dora.k");

    // One of an older release, whose row does not say the kind.
    old.space_id = "00000000-0000-0000-0000-000000000000".parse().unwrap();
    old.changes = "[]".to_owned();
    old.used_at = Some(old.created_at);
    old.outcome = Some("done".to_owned());
    for (n, name) in ["dora.k", "staff"].into_iter().enumerate() {
        old.id = format!("old-{n}");
        name.clone_into(&mut old.space_name);
        let inserted = store.insert_review(&old, 99, w.hub.app.now());
        assert!(w.hub.runtime.block_on(inserted).unwrap());
        let review = w.read(&old.id);
        assert_eq!(review["state"], "done", "{review}");
        assert!(review.get("space").is_none(), "{review}");
        assert!(review.get("object").is_none(), "{review}");
        let page = w.page(&old.id).text();
        assert!(
            page.contains("A one-time password, if it made one"),
            "{page}"
        );
    }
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
            .block_on(w.hub.app.store.put_attachment(
                &Attachment {
                    space_id: id,
                    integration_id: integration.id,
                    attached_as: AttachedAs::Viewer,
                    attached_by: admin.id,
                    attached_at: 1,
                },
                w.owner_of(id),
            ))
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
    w.still_of(&id, "done", "node", "node-b");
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
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE \"{schema}\".versions SET plan = '{{\"kind\":\"from_the_next_release\"}}' \
             WHERE id = '{}'",
            two.id
        )))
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

// ------------------------------------------------------ the roles (AC7)

const DEPLOYER: [&str; 4] = [
    "space.open",
    "space.deployments.read",
    "space.settings.read",
    "space.deploy",
];

fn space_role_of(key: &str) -> openseat_store::model::SpaceRole {
    openseat_store::model::SpaceRole::parse(key).unwrap()
}

impl World {
    /// The role as the API shows it, or `null`.
    fn role(&self, kind: &str, name: &str) -> Value {
        let reply = self.admin_api("GET", &format!("/api/v1/roles/{kind}/{name}"), None);
        if reply.status == 404 {
            return Value::Null;
        }
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    }

    fn key_of(&self, kind: &str, name: &str) -> String {
        self.role(kind, name)["key"].as_str().unwrap().to_owned()
    }

    fn make_deployer(&self) {
        self.make_role(&json!({
            "kind": "space", "name": "deployer", "description": "Deploys.",
            "permissions": DEPLOYER
        }));
    }

    /// The space `sales` of `pub-owner`, with the visibility given.
    /// The owner of the space, as it is stored.
    fn owner_of(&self, space: openseat_types::id::SpaceId) -> openseat_store::model::Owner {
        use openseat_store::repo::SpaceRepo;
        let found = self.hub.runtime.block_on(self.hub.app.store.space(space));
        found.unwrap().expect("the space").owner
    }

    fn add_space(
        &self,
        name: &str,
        visibility: openseat_types::project::Visibility,
    ) -> openseat_types::id::SpaceId {
        self.hub.add_space(
            name,
            "pub-owner",
            visibility,
            None,
            "static",
            plain_hub::T0 + 1,
        )
    }

    /// A token of the administrator that follows the space role in `sales`.
    fn follower(&self, label: &str, role: &str) {
        let body = json!({ "label": label, "scopes": [format!("space-role:{role}:sales")] });
        let made = self.admin_api("POST", "/api/v1/tokens", Some(&body.to_string()));
        assert_eq!(made.status, 201, "{}", made.text());
    }

    fn labels_of_tokens(&self) -> Vec<String> {
        use openseat_store::repo::TokenRepo;
        let mut labels: Vec<String> = self
            .hub
            .runtime
            .block_on(self.hub.app.store.list_tokens(None))
            .unwrap()
            .into_iter()
            .map(|t| t.label)
            .collect();
        labels.sort();
        labels
    }

    /// The keys of the roles of the rules of a space, sorted.
    fn rule_keys(&self, space: openseat_types::id::SpaceId) -> Vec<String> {
        use openseat_store::repo::AccessRepo;
        let mut keys: Vec<String> = self
            .hub
            .runtime
            .block_on(self.hub.app.store.list_access_rules(space))
            .unwrap()
            .into_iter()
            .map(|rule| rule.role.key().map(|k| k.to_string()).unwrap_or_default())
            .collect();
        keys.sort();
        keys
    }

    /// Agrees to a review whose object is no longer the one it noted.
    fn refused_as_changed(&self, id: &str, name: &str, what: &str) {
        let failed = self.agree(id, name);
        assert_eq!(failed.status, 409, "{what}: {}", failed.text());
        assert_eq!(self.outcome(id), "review.object_changed", "{what}");
    }

    /// The role of a group, as the API shows it.
    fn role_of_group(&self, name: &str) -> Value {
        let group = self
            .admin_api("GET", &format!("/api/v1/groups/{name}"), None)
            .json();
        group.get("role").cloned().unwrap_or(Value::Null)
    }

    fn outcome(&self, id: &str) -> String {
        let outcome = self.row(id).outcome.unwrap_or_default();
        outcome.split(' ').next().unwrap_or_default().to_owned()
    }

    fn patch_role(&self, kind: &str, name: &str, body: &Value) {
        let revision = self.role(kind, name)["revision"].to_string();
        let reply = common::http(
            self.hub.port,
            "PATCH",
            &self.hub.host(),
            &format!("/api/v1/roles/{kind}/{name}"),
            &[
                ("Authorization", &format!("Bearer {}", self.hub.admin)),
                ("Content-Type", "application/json"),
                ("If-Match", &revision),
            ],
            Some(body.to_string().as_bytes()),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
    }

    fn delete_role(&self, kind: &str, name: &str) {
        let reply = self.admin_api("DELETE", &format!("/api/v1/roles/{kind}/{name}"), None);
        assert_eq!(reply.status, 200, "{}", reply.text());
    }
}

#[test]
fn a_role_is_made_changed_and_deleted_by_strong_reviews() {
    let w = world();
    let _ = w.hub.person("pub-owner", "publisher");
    let _ = w.hub.person("pub-plain", "publisher");
    w.hub.group("ops", &["pub-plain"]);
    let sales = w.add_space("sales", openseat_types::project::Visibility::Private);

    // Made.
    let reply = w.prepare(json!({ "kind": "role_create", "role": {
        "kind": "space", "name": "deployer", "description": "Deploys.", "permissions": DEPLOYER
    } }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    let review = reply.json();
    assert_eq!(review["strength"], "strong");
    assert_eq!(
        review["object"],
        json!({ "kind": "role", "name": "deployer" })
    );
    let id = review["id"].as_str().unwrap().to_owned();
    let text = w.page(&id).text();
    assert!(text.contains("change the role <strong>deployer"), "{text}");
    assert!(
        text.contains("The space role deployer is created."),
        "{text}"
    );
    assert!(text.contains("type the name of the role"), "{text}");
    for name in DEPLOYER {
        let entry = openseat_types::permissions::CATALOGUE
            .iter()
            .find(|e| e.name == name)
            .unwrap();
        assert!(
            text.contains(&format!("It holds {name}: {}", entry.description)),
            "{name}: {text}"
        );
    }
    assert_eq!(w.agree(&id, "deploy").status, 400);
    assert_eq!(w.role("space", "deployer"), Value::Null);
    let done = w.agree(&id, "deployer");
    assert_eq!(done.status, 303, "{}", done.text());
    let made = w.role("space", "deployer");
    let mut held: Vec<&str> = DEPLOYER.to_vec();
    held.sort_unstable();
    let shown: Vec<String> = serde_json::from_value(made["permissions"].clone()).unwrap();
    let mut sorted = shown.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, held);

    // Changed: whom it reaches is on the page (CUJ-R4).
    let key = space_role_of(made["key"].as_str().unwrap());
    w.hub.grant_user(sales, "pub-plain", key);
    w.hub.grant_group(sales, "ops", key);
    w.follower("ci", "deployer");
    w.follower("nightly", "deployer");
    let mut more = DEPLOYER.to_vec();
    more.push("space.secrets.edit");
    let id = w.prepared(json!({
        "kind": "role_update", "role_kind": "space", "name": "deployer",
        "revision": made["revision"], "update": { "permissions": more }
    }));
    let text = w.page(&id).text();
    for words in [
        "The space role deployer changes.",
        "It gains space.secrets.edit: Set and delete the secrets of the space.",
        "It reaches 0 accounts, 0 groups, 2 access rules in 1 space.",
        "2 tokens follow it: ",
        "ci of admin",
        "nightly of admin",
    ] {
        assert!(text.contains(words), "{words}: {text}");
    }
    assert!(!text.contains("It loses"), "{text}");
    assert!(!text.contains("It gains space.open"), "{text}");
    let done = w.agree(&id, "deployer");
    assert_eq!(done.status, 303, "{}", done.text());
    let changed = w.role("space", "deployer");
    assert!(
        changed["permissions"]
            .as_array()
            .unwrap()
            .contains(&json!("space.secrets.edit")),
        "{changed}"
    );
    let events = w.events_of("role.updated");
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0]
            .to_string()
            .contains(r#""added":["space.secrets.edit"]"#),
        "{events:?}"
    );

    // Deleted: a role in use needs one to take its place.
    let reply = w.prepare(json!({
        "kind": "role_delete", "role_kind": "space", "name": "deployer"
    }));
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code_of(&reply), "role.in_use");
    let id = w.prepared(json!({
        "kind": "role_delete", "role_kind": "space", "name": "deployer",
        "replace_with": "viewer"
    }));
    let text = w.page(&id).text();
    for words in [
        "The space role deployer is deleted.",
        "The space role viewer takes its place: 0 accounts, 0 groups, 2 access rules in 1 space",
        "These 2 tokens are revoked: ",
        "ci of admin",
        "nightly of admin",
    ] {
        assert!(text.contains(words), "{words}: {text}");
    }
    let before = w.labels_of_tokens();
    assert!(before.contains(&"ci".to_owned()), "{before:?}");
    let done = w.agree(&id, "deployer");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(w.role("space", "deployer"), Value::Null);
    assert_eq!(w.rule_keys(sales), ["viewer", "viewer"]);
    let left = w.labels_of_tokens();
    assert!(!left.contains(&"ci".to_owned()), "{left:?}");
    assert!(!left.contains(&"nightly".to_owned()), "{left:?}");
    assert_eq!(w.events_of("role.deleted").len(), 1);
}

#[test]
fn a_role_is_renamed_by_the_name_it_has() {
    let w = world();
    w.make_deployer();
    let revision = w.role("space", "deployer")["revision"].clone();
    let id = w.prepared(json!({
        "kind": "role_update", "role_kind": "space", "name": "deployer",
        "revision": revision, "update": { "name": "releaser" }
    }));
    assert!(
        w.page(&id)
            .text()
            .contains("Its name changes from deployer to releaser.")
    );
    assert_eq!(w.agree(&id, "releaser").status, 400);
    assert_eq!(w.agree(&id, "deployer").status, 303);
    assert_eq!(w.role("space", "deployer"), Value::Null);
    assert_eq!(w.role("space", "releaser")["name"], "releaser");
}

#[test]
fn an_edit_of_viewer_says_how_many_spaces_are_open_to_all() {
    use openseat_types::project::Visibility;
    let w = world();
    let _ = w.hub.person("pub-owner", "publisher");
    w.add_space("sales", Visibility::Private);
    w.add_space("intranet", Visibility::AllUsers);
    w.add_space("site", Visibility::Public);
    let viewer = w.role("space", "viewer");
    let id = w.prepared(json!({
        "kind": "role_update", "role_kind": "space", "name": "viewer",
        "revision": viewer["revision"], "update": { "permissions": ["space.open"] }
    }));
    let text = w.page(&id).text();
    assert!(
        text.contains("2 spaces open to all users or to everyone give this role."),
        "{text}"
    );
    // The server role `viewer` has it as its reach.
    assert!(
        text.contains("The server role viewer names it, as the reach"),
        "{text}"
    );
}

#[test]
fn a_group_gets_and_loses_a_server_role_by_a_review() {
    let w = world();
    for name in ["mia", "ned"] {
        let _ = w.hub.person(name, "viewer");
    }
    w.hub.group("team", &["mia", "ned"]);
    let reply = w.prepare(json!({ "kind": "group_role", "name": "team", "role": "publisher" }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(
        reply.json()["object"],
        json!({ "kind": "group", "name": "team" })
    );
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let text = w.page(&id).text();
    assert!(
        text.contains("The group team gets the server role publisher."),
        "{text}"
    );
    assert!(text.contains("Its 2 members hold it at once."), "{text}");
    assert_eq!(w.agree(&id, "team").status, 303);
    assert_eq!(w.role_of_group("team"), "publisher");
    // The same again changes nothing, and is refused.
    let reply = w.prepare(json!({ "kind": "group_role", "name": "team", "role": "publisher" }));
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(code_of(&reply), "request.invalid");
    let id = w.prepared(json!({ "kind": "group_role", "name": "team", "role": null }));
    let text = w.page(&id).text();
    assert!(
        text.contains("The group team loses the server role publisher."),
        "{text}"
    );
    assert_eq!(w.agree(&id, "team").status, 303);
    assert_eq!(w.role_of_group("team"), Value::Null);
    let reply = w.prepare(json!({ "kind": "group_role", "name": "team", "role": null }));
    assert_eq!(code_of(&reply), "request.invalid", "{}", reply.text());
    // Groups hold `admin` only where the configuration says so.
    let reply = w.prepare(json!({ "kind": "group_role", "name": "team", "role": "admin" }));
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(code_of(&reply), "role.invalid");
    assert!(
        reply.text().contains("auth.groups_may_hold_admin"),
        "{}",
        reply.text()
    );
}

#[test]
fn a_group_of_a_provider_gets_a_server_role_by_a_review() {
    let w = world_with_a_provider();
    // The Hub made the group `devs` of the provider's map as it started, or
    // it is made here as the first sign-in would.
    if w.group_members("devs").is_none() {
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
                    name: "devs".to_owned(),
                    source: "corp".to_owned(),
                })
                .await
                .unwrap();
        });
    }
    let id = w.prepared(json!({ "kind": "group_role", "name": "devs", "role": "publisher" }));
    let done = w.agree(&id, "devs");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(w.role_of_group("devs"), "publisher");
}

#[test]
fn an_account_gets_a_custom_role_by_a_review() {
    let w = world();
    w.make_account_manager();
    let key = w.key_of("server", "account-manager");
    let _ = w.hub.person("erin", "viewer");
    let id = w.prepared(json!({ "kind": "user_role", "name": "erin", "role": "account-manager" }));
    let text = w.page(&id).text();
    assert!(
        text.contains("changes from viewer to account-manager."),
        "{text}"
    );
    assert_eq!(w.agree(&id, "erin").status, 303);
    assert_eq!(
        w.user("erin").unwrap().role.key().map(|k| k.to_string()),
        Some(key.clone())
    );
    // Back, from the custom role by its name.
    let id = w.prepared(json!({ "kind": "user_role", "name": "erin", "role": "admin" }));
    let text = w.page(&id).text();
    assert!(
        text.contains("changes from account-manager to admin."),
        "{text}"
    );
    let id = w.prepared(json!({
        "kind": "user_create", "name": "finn", "role": "account-manager"
    }));
    let text = w.page(&id).text();
    assert!(
        text.contains("The account finn is created with the role account-manager"),
        "{text}"
    );
    assert_eq!(w.agree(&id, "finn").status, 200);
    assert_eq!(
        w.user("finn").unwrap().role.key().map(|k| k.to_string()),
        Some(key)
    );
}

#[test]
fn what_the_role_routes_refuse_is_refused_when_the_review_is_prepared() {
    let w = world();
    w.make_deployer();
    w.make_account_manager();
    w.make_role(&json!({ "kind": "space", "name": "taken", "permissions": ["space.open"] }));
    w.make_role(&json!({ "kind": "space", "name": "named", "permissions": ["space.open"] }));
    w.make_role(&json!({
        "kind": "server", "name": "namer", "permissions": [], "reach": "named"
    }));
    w.hub.group("team", &[]);
    let role = |kind: &str, name: &str, permissions: &[&str], reach: Option<&str>| {
        let mut role = json!({ "kind": kind, "name": name, "permissions": permissions });
        if let Some(reach) = reach {
            role["reach"] = json!(reach);
        }
        json!({ "kind": "role_create", "role": role })
    };
    let update = |kind: &str, name: &str, revision: i64, update: Value| {
        json!({ "kind": "role_update", "role_kind": kind, "name": name, "revision": revision,
                "update": update })
    };
    for (change, status, code) in [
        (
            role("space", "blind", &["space.logs.read"], None),
            400,
            "role.invalid",
        ),
        (
            role("server", "sneaky", &["server.roles.manage"], None),
            400,
            "role.permission_reserved",
        ),
        (
            role("server", "maker", &["server.spaces.create"], Some("viewer")),
            400,
            "role.reach_too_narrow",
        ),
        (
            role("server", "lost", &[], Some("nowhere")),
            400,
            "role.not_found",
        ),
        (
            role("space", "deployer", &["space.open"], None),
            409,
            "conflict.name_taken",
        ),
        (
            update("server", "admin", 1, json!({ "description": "x" })),
            409,
            "role.locked",
        ),
        (
            update("space", "viewer", 1, json!({ "name": "reader" })),
            409,
            "role.seeded",
        ),
        (
            update("space", "deployer", 1, json!({ "name": "taken" })),
            409,
            "conflict.name_taken",
        ),
        (
            update("space", "deployer", 1, json!({ "name": "viewer" })),
            400,
            "role.invalid",
        ),
        // What only a galaxy role has, and what a galaxy role has not.
        (
            json!({ "kind": "role_create", "role": {
                "kind": "space", "name": "orbit", "permissions": ["space.open"],
                "space_role": "viewer"
            } }),
            400,
            "role.invalid",
        ),
        (
            update(
                "space",
                "deployer",
                1,
                json!({ "description": "x", "space_role": "viewer" }),
            ),
            400,
            "role.invalid",
        ),
        (
            role("galaxy", "orbit", &["galaxy.open"], Some("viewer")),
            400,
            "role.invalid",
        ),
        (
            update("galaxy", "member", 1, json!({ "every_space": "viewer" })),
            400,
            "role.invalid",
        ),
        (
            update("galaxy", "member", 1, json!({ "name": "orbiter" })),
            409,
            "role.seeded",
        ),
        // A revision that is not the role's, and a role that is not there.
        (
            update("space", "deployer", 7, json!({ "description": "x" })),
            409,
            "conflict.revision",
        ),
        (
            update("space", "ghost", 1, json!({ "description": "x" })),
            404,
            "request.not_found",
        ),
        // Nothing to change: empty, and what it has already.
        (
            update("space", "deployer", 1, json!({})),
            400,
            "request.invalid",
        ),
        (
            update(
                "space",
                "deployer",
                1,
                json!({ "name": "deployer", "description": "Deploys.", "permissions": DEPLOYER }),
            ),
            400,
            "request.invalid",
        ),
        (
            json!({ "kind": "role_delete", "role_kind": "space", "name": "viewer" }),
            409,
            "role.seeded",
        ),
        (
            json!({ "kind": "role_delete", "role_kind": "space", "name": "ghost" }),
            404,
            "request.not_found",
        ),
        (
            json!({ "kind": "role_delete", "role_kind": "space", "name": "deployer",
                    "replace_with": "nowhere" }),
            400,
            "role.not_found",
        ),
        // A role that another role names: with a replacement too (AC-20).
        (
            json!({ "kind": "role_delete", "role_kind": "space", "name": "named",
                    "replace_with": "viewer" }),
            409,
            "role.in_use",
        ),
        (
            json!({ "kind": "group_role", "name": "team", "role": "nowhere" }),
            400,
            "role.not_found",
        ),
        (
            json!({ "kind": "group_role", "name": "nogroup", "role": "publisher" }),
            404,
            "request.not_found",
        ),
    ] {
        let reply = w.prepare(change.clone());
        assert_eq!(
            (reply.status, code_of(&reply).as_str()),
            (status, code),
            "{change}: {}",
            reply.text()
        );
        assert!(reply.json().get("id").is_none(), "{change}");
    }
    assert_eq!(w.role("space", "deployer")["revision"], 1);
    // No review was kept: five still fit.
    for n in 0..5 {
        w.prepared(role("space", &format!("r-{n}"), &["space.open"], None));
    }
}

#[test]
fn a_role_changed_in_between_refuses_its_review_and_nothing_is_made() {
    let w = world();
    for name in ["pub-owner", "pub-plain"] {
        let _ = w.hub.person(name, "publisher");
    }
    let sales = w.add_space("sales", openseat_types::project::Visibility::Private);
    w.make_deployer();
    let refused = |id: &str, name: &str, what: &str| w.refused_as_changed(id, name, what);
    let delete = json!({
        "kind": "role_delete", "role_kind": "space", "name": "deployer", "replace_with": "viewer"
    });

    // An edit, after another edit and before a delete.
    let id = w.prepared(json!({
        "kind": "role_update", "role_kind": "space", "name": "deployer", "revision": 1,
        "update": { "permissions": ["space.open"] }
    }));
    let late = w.prepared(delete.clone());
    w.patch_role("space", "deployer", &json!({ "description": "Else." }));
    refused(&id, "deployer", "an update after an edit");
    refused(&late, "deployer", "a delete after an edit");
    let role = w.role("space", "deployer");
    assert_eq!(role["permissions"].as_array().unwrap().len(), 4, "{role}");
    assert_eq!(role["description"], "Else.");

    // One more rule, then one more token, than the page listed.
    let key = w.key_of("space", "deployer");
    let id = w.prepared(delete.clone());
    w.hub.grant_user(sales, "pub-plain", space_role_of(&key));
    refused(&id, "deployer", "a delete after one more rule");
    w.follower("ci", "deployer");
    let id = w.prepared(delete.clone());
    // One token gone and one come: the count is the same.
    let ci = w.role("space", "deployer")["followers"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    w.follower("nightly", "deployer");
    let gone = w.admin_api("DELETE", &format!("/api/v1/tokens/{ci}"), None);
    assert_eq!(gone.status, 204, "{}", gone.text());
    refused(&id, "deployer", "a delete after another token");
    let labels = w.labels_of_tokens();
    assert!(labels.contains(&"nightly".to_owned()), "{labels:?}");
    assert_eq!(w.rule_keys(sales), [key.as_str()]);

    // One more server role that names it.
    let id = w.prepared(delete.clone());
    w.make_role(&json!({
        "kind": "server", "name": "namer", "permissions": [], "reach": "deployer"
    }));
    refused(&id, "deployer", "a delete after one more role names it");
    w.delete_role("server", "namer");

    // A name taken since.
    let id = w.prepared(json!({ "kind": "role_create", "role": {
        "kind": "space", "name": "late", "permissions": ["space.open", "space.deploy"]
    } }));
    w.make_role(&json!({ "kind": "space", "name": "late", "permissions": ["space.open"] }));
    refused(&id, "late", "a create of a name taken since");
    assert_eq!(
        w.role("space", "late")["permissions"],
        json!(["space.open"])
    );
    assert_eq!(w.key_of("space", "deployer"), key);
    assert_eq!(w.rule_keys(sales), [key]);
}

/// A role deleted and made again under its name is another role, which may
/// hold more than the page showed.
#[test]
fn a_role_made_again_under_its_name_is_not_the_one_a_review_noted() {
    use openseat_store::model::ServerRole;
    let w = world();
    let _ = w.hub.person("vwr", "viewer");
    w.hub.group("team", &["vwr"]);
    w.make_deployer();
    let key = w.key_of("space", "deployer");
    let refused = |id: &str, name: &str, what: &str| w.refused_as_changed(id, name, what);
    let delete = json!({
        "kind": "role_delete", "role_kind": "space", "name": "deployer", "replace_with": "reader"
    });
    // The role that takes the place of a deleted one.
    let reader = json!({ "kind": "space", "name": "reader", "permissions": ["space.open"] });
    w.make_role(&reader);
    let id = w.prepared(delete.clone());
    w.delete_role("space", "reader");
    refused(&id, "deployer", "a delete whose replacement is gone");
    w.make_role(&reader);
    let id = w.prepared(delete);
    w.delete_role("space", "reader");
    w.make_role(&reader);
    refused(
        &id,
        "deployer",
        "a delete whose replacement is another role",
    );
    assert_eq!(w.key_of("space", "deployer"), key);

    // A space role a server role names, made again under its name.
    let id = w.prepared(json!({ "kind": "role_create", "role": {
        "kind": "server", "name": "auditor", "permissions": [], "every_space": "reader"
    } }));
    w.delete_role("space", "reader");
    w.make_role(&json!({
        "kind": "space", "name": "reader", "permissions": ["space.open", "space.logs.read"]
    }));
    refused(&id, "auditor", "a create that names another role");
    assert_eq!(w.role("server", "auditor"), Value::Null);

    // The server role a review gives.
    let ops = |permissions: &[&str]| {
        w.make_role(&json!({ "kind": "server", "name": "ops", "permissions": permissions }));
    };
    for (what, change, name) in [
        (
            "a group's role",
            json!({ "kind": "group_role", "name": "team", "role": "ops" }),
            "team",
        ),
        (
            "an account's role",
            json!({ "kind": "user_role", "name": "vwr", "role": "ops" }),
            "vwr",
        ),
        (
            "a new account's role",
            json!({ "kind": "user_create", "name": "new", "role": "ops" }),
            "new",
        ),
    ] {
        ops(&["server.status.read"]);
        let id = w.prepared(change);
        w.delete_role("server", "ops");
        ops(&[
            "server.status.read",
            "server.users.manage",
            "server.users.read",
        ]);
        refused(&id, name, what);
        w.delete_role("server", "ops");
    }
    assert_eq!(w.role_of_group("team"), Value::Null);
    assert_eq!(w.user("vwr").unwrap().role, ServerRole::Viewer);
    assert!(w.user("new").is_none());
}

#[test]
fn an_account_manager_cannot_prepare_a_role_beyond_their_own() {
    let w = world();
    w.make_role(&json!({
        "kind": "server", "name": "people",
        "permissions": [
            "server.spaces.create", "server.users.read", "server.users.manage",
            "server.groups.read", "server.groups.manage"
        ],
        "reach": "*"
    }));
    w.make_role(&json!({
        "kind": "server", "name": "auditor", "permissions": [], "every_space": "viewer"
    }));
    let _ = w.hub.person("vwr", "viewer");
    let _ = w.hub.person("adm2", "admin");
    let _ = w.hub.person("mgr", "viewer");
    w.give_role("mgr", "people");
    w.hub.group("crew", &["adm2"]);
    let mgr = token_of(&w.hub, &w.hub.cookie_of("mgr"), "mgr-1");
    for (change, code) in [
        (
            json!({ "kind": "user_role", "name": "vwr", "role": "admin" }),
            "role.not_held",
        ),
        (
            json!({ "kind": "user_create", "name": "new", "role": "auditor" }),
            "role.not_held",
        ),
        // An account or a group that holds more than they do (AC-18).
        (
            json!({ "kind": "user_role", "name": "adm2", "role": "viewer" }),
            "role.target_exceeds",
        ),
        (
            json!({ "kind": "user_disable", "name": "adm2" }),
            "role.target_exceeds",
        ),
        (
            json!({ "kind": "user_reset_password", "name": "adm2" }),
            "role.target_exceeds",
        ),
        (
            json!({ "kind": "group_create", "name": "new", "members": ["adm2"] }),
            "role.target_exceeds",
        ),
        (
            json!({ "kind": "group_members", "name": "crew", "remove": ["adm2"] }),
            "role.target_exceeds",
        ),
        (
            json!({ "kind": "group_delete", "name": "crew" }),
            "role.target_exceeds",
        ),
    ] {
        let reply = w.prepare_by(&mgr, &change);
        assert_eq!(reply.status, 403, "{change}: {}", reply.text());
        assert_eq!(code_of(&reply), code, "{change}: {}", reply.text());
    }
    // The token's scope is the same for what they may give.
    for change in [
        json!({ "kind": "user_create", "name": "new", "role": "viewer" }),
        json!({ "kind": "user_role", "name": "vwr", "role": "people" }),
        json!({ "kind": "group_role", "name": "crew", "role": "viewer" }),
    ] {
        let reply = w.prepare_by(&mgr, &change);
        assert_eq!(reply.status, 201, "{change}: {}", reply.text());
    }
    // A change of a role is the administrator's alone.
    let reply = w.prepare_by(
        &mgr,
        &json!({ "kind": "role_delete", "role_kind": "server", "name": "auditor" }),
    );
    assert_eq!(code_of(&reply), "auth.forbidden", "{}", reply.text());
    assert!(
        reply.text().contains("server.roles.manage"),
        "{}",
        reply.text()
    );
}

#[test]
fn the_words_of_a_role_make_free_text_visible() {
    let w = world();
    let _ = w.hub.person("pub-owner", "publisher");
    w.add_space("sales", openseat_types::project::Visibility::Private);
    let odd = "<b>bold</b>\u{1b}[31m\u{202e}";
    let id = w.prepared(json!({ "kind": "role_create", "role": {
        "kind": "space", "name": "deployer", "description": odd, "permissions": ["space.open"]
    } }));
    let plain = |text: &str, written_out: &str| {
        assert!(!text.contains("<b>bold"), "{text}");
        assert!(text.contains("&lt;b&gt;bold"), "{text}");
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{202e}'),
            "{text}"
        );
        assert!(text.contains(written_out), "{text}");
    };
    plain(&w.page(&id).text(), "\\u{202e}");
    assert_eq!(w.agree(&id, "deployer").status, 303);
    // The label of a token that follows it: a label holds no control or
    // direction character, but letters that look like others.
    w.follower("<b>bold</b>\u{0430}", "deployer");
    let id = w.prepared(json!({
        "kind": "role_update", "role_kind": "space", "name": "deployer", "revision": 1,
        "update": { "permissions": ["space.open", "space.logs.read"] }
    }));
    plain(&w.page(&id).text(), "\\u{0430}");
}

// ------------------------------------------ what the review of AC7 found

/// A Hub where a group may hold `admin`.
fn world_where_groups_hold_admin() -> World {
    let hub = PlainHub::start(&format!("{ON}[auth]\ngroups_may_hold_admin = true\n"));
    let cookie = hub.cookie_of("admin");
    let token = token_of(&hub, &cookie, "admin-1");
    World { hub, cookie, token }
}

impl World {
    /// The role of a group set by the administrator, through a review.
    fn set_group_role(&self, group: &str, role: &str) {
        let id = self.prepared(json!({ "kind": "group_role", "name": group, "role": role }));
        let done = self.agree(&id, group);
        assert_eq!(done.status, 303, "{}", done.text());
    }

    /// An account with this server role: its cookie and a dashboard token.
    fn holder_of(&self, name: &str, role: &str) -> (String, String) {
        let _ = self.hub.person(name, "viewer");
        if role != "viewer" {
            self.give_role(name, role);
        }
        let cookie = self.hub.cookie_of(name);
        let token = token_of(&self.hub, &cookie, &format!("{name}-1"));
        (cookie, token)
    }

    /// A review by this account, prepared.
    fn prepared_by(&self, token: &str, change: &Value) -> String {
        let reply = self.prepare_by(token, change);
        assert_eq!(reply.status, 201, "{change}: {}", reply.text());
        reply.json()["id"].as_str().unwrap().to_owned()
    }

    /// The accounts of a group as a sign-in at a provider sets them: the
    /// group's revision does not move.
    fn swap_member(&self, group: &str, out: &str, into: &str) {
        let (out, into) = (self.user(out).unwrap().id, self.user(into).unwrap().id);
        self.hub.runtime.block_on(async {
            let store = &self.hub.app.store;
            let before = store.group_by_name(group).await.unwrap().unwrap();
            store.remove_group_member(before.id, out).await.unwrap();
            store
                .add_group_member(before.id, into, self.hub.app.now())
                .await
                .unwrap();
            let after = store.group_by_name(group).await.unwrap().unwrap();
            assert_eq!(after.revision, before.revision);
        });
    }
}

/// AC-20: a space role that a server role names is not deleted, with a
/// replacement or without one, and no review of it is prepared.
#[test]
fn a_space_role_that_a_server_role_names_is_not_replaced() {
    let w = world();
    w.make_deployer();
    w.make_role(&json!({
        "kind": "server", "name": "namer", "permissions": [], "reach": "deployer"
    }));
    for replace_with in [None, Some("viewer")] {
        let mut change = json!({
            "kind": "role_delete", "role_kind": "space", "name": "deployer"
        });
        let mut path = "/api/v1/roles/space/deployer".to_owned();
        if let Some(other) = replace_with {
            change["replace_with"] = json!(other);
            path = format!("{path}?replace_with={other}");
        }
        for (how, reply) in [
            ("a review", w.prepare(change)),
            ("the route", w.admin_api("DELETE", &path, None)),
        ] {
            let text = reply.text();
            assert_eq!(reply.status, 409, "{how} {replace_with:?}: {text}");
            assert_eq!(code_of(&reply), "role.in_use", "{how} {replace_with:?}");
            assert!(text.contains("`namer`"), "{how}: {text}");
            assert!(!text.contains("--replace-with"), "{how}: {text}");
        }
    }
    assert_eq!(w.role("space", "deployer")["revision"], 1);
}

/// AC-20: replacing may widen, and the page says what the holders gain.
#[test]
fn the_delete_of_a_role_says_what_its_holders_gain_and_lose() {
    let w = world();
    w.make_role(&json!({
        "kind": "server", "name": "ops", "permissions": ["server.status.read"]
    }));
    let _ = w.hub.person("vwr", "viewer");
    w.give_role("vwr", "ops");
    let id = w.prepared(json!({
        "kind": "role_delete", "role_kind": "server", "name": "ops", "replace_with": "admin"
    }));
    let text = w.page(&id).text();
    for words in [
        "The server role admin takes its place: 1 account, 0 groups, 0 access rules in 0 spaces",
        "They gain server.users.manage: ",
        "They gain server.roles.manage: ",
        "Their reach changes from the space role viewer to every space role.",
        "The role they get in every space changes from none to the space role owner.",
        "Every account, and every member of a group, that holds it becomes an administrator.",
    ] {
        assert!(text.contains(words), "{words}: {text}");
    }
    assert!(!text.contains("They gain server.status.read"), "{text}");
    assert!(!text.contains("They lose"), "{text}");
    let done = w.agree(&id, "ops");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(w.user("vwr").unwrap().role.key().as_deref(), Some("admin"));
    assert_eq!(w.role("server", "ops"), Value::Null);

    // A space role, held by a rule.
    let _ = w.hub.person("pub-owner", "publisher");
    let _ = w.hub.person("pub-plain", "publisher");
    let sales = w.add_space("sales", openseat_types::project::Visibility::Private);
    w.make_role(&json!({
        "kind": "space", "name": "log-reader",
        "permissions": ["space.open", "space.logs.read", "space.deployments.read"]
    }));
    w.hub.grant_user(
        sales,
        "pub-plain",
        space_role_of(&w.key_of("space", "log-reader")),
    );
    let delete = |other: &str| {
        w.prepared(json!({
            "kind": "role_delete", "role_kind": "space", "name": "log-reader",
            "replace_with": other
        }))
    };
    let text = w.page(&delete("owner")).text();
    for words in [
        "They gain space.delete: ",
        "They gain space.access.manage: ",
    ] {
        assert!(text.contains(words), "{words}: {text}");
    }
    for words in [
        "They lose",
        "They gain space.open",
        "becomes an administrator",
    ] {
        assert!(!text.contains(words), "{words}: {text}");
    }
    // Less than it: the page says what goes.
    w.make_role(&json!({ "kind": "space", "name": "opener", "permissions": ["space.open"] }));
    let text = w.page(&delete("opener")).text();
    assert!(text.contains("They lose space.logs.read: "), "{text}");
    assert!(!text.contains("They gain"), "{text}");
}

/// A role changed after the page was made may hold more than the page's
/// reader knew: it is compared by its revision too.
#[test]
fn a_role_edited_in_between_is_not_the_one_a_review_noted() {
    let w = world();
    let _ = w.hub.person("vwr", "viewer");
    w.hub.group("team", &["vwr"]);
    w.make_deployer();
    w.make_role(&json!({ "kind": "space", "name": "reader", "permissions": ["space.open"] }));
    w.make_role(&json!({
        "kind": "server", "name": "ops", "permissions": ["server.status.read"]
    }));
    w.make_role(&json!({
        "kind": "server", "name": "auditor", "permissions": [], "every_space": "reader"
    }));
    for (n, (what, change, name, edited)) in [
        (
            "a group's role",
            json!({ "kind": "group_role", "name": "team", "role": "ops" }),
            "team",
            ("server", "ops"),
        ),
        (
            "an account's role",
            json!({ "kind": "user_role", "name": "vwr", "role": "ops" }),
            "vwr",
            ("server", "ops"),
        ),
        (
            "a new account's role",
            json!({ "kind": "user_create", "name": "new", "role": "ops" }),
            "new",
            ("server", "ops"),
        ),
        (
            "the replacement of a deleted role",
            json!({
                "kind": "role_delete", "role_kind": "space", "name": "deployer",
                "replace_with": "reader"
            }),
            "deployer",
            ("space", "reader"),
        ),
        (
            "the reach of a new role",
            json!({ "kind": "role_create", "role": {
                "kind": "server", "name": "fresh", "permissions": [], "reach": "reader"
            } }),
            "fresh",
            ("space", "reader"),
        ),
        (
            "the every-space role of a new role",
            json!({ "kind": "role_create", "role": {
                "kind": "server", "name": "fresh", "permissions": [], "every_space": "reader"
            } }),
            "fresh",
            ("space", "reader"),
        ),
        (
            "the reach of a changed role",
            json!({
                "kind": "role_update", "role_kind": "server", "name": "auditor", "revision": 1,
                "update": { "reach": "reader" }
            }),
            "auditor",
            ("space", "reader"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = w.prepared(change);
        let (kind, role) = edited;
        let more = match (kind, n % 2) {
            ("server", 0) => json!(["server.status.read", "server.users.read"]),
            ("server", _) => json!(["server.status.read"]),
            (_, 0) => json!(["space.open"]),
            _ => json!(["space.open", "space.logs.read"]),
        };
        let revision = w.role(kind, role)["revision"].clone();
        w.patch_role(kind, role, &json!({ "permissions": more }));
        assert_ne!(w.role(kind, role)["revision"], revision, "{what}");
        w.refused_as_changed(&id, name, what);
    }
    assert_eq!(w.role_of_group("team"), Value::Null);
    assert_eq!(
        w.user("vwr").unwrap().role,
        openseat_store::model::ServerRole::Viewer
    );
    assert!(w.user("new").is_none());
    assert_eq!(w.role("space", "deployer")["revision"], 1);
    assert_eq!(w.role("server", "fresh"), Value::Null);
    assert_eq!(w.role("server", "auditor")["revision"], 1);
}

#[test]
fn a_member_changed_in_between_refuses_the_role_of_the_group() {
    let w = world();
    for name in ["mia", "ned", "pat"] {
        let _ = w.hub.person(name, "viewer");
    }
    w.hub.group("team", &["mia", "ned"]);
    let id = w.prepared(json!({ "kind": "group_role", "name": "team", "role": "publisher" }));
    // As many members, and one of them another.
    w.swap_member("team", "ned", "pat");
    w.refused_as_changed(&id, "team", "a group with another member");
    assert_eq!(w.role_of_group("team"), Value::Null);
}

#[test]
fn a_group_gets_admin_where_the_configuration_allows_it() {
    let w = world_where_groups_hold_admin();
    let _ = w.hub.person("mia", "viewer");
    w.hub.group("admins", &["mia"]);
    let id = w.prepared(json!({ "kind": "group_role", "name": "admins", "role": "admin" }));
    let text = w.page(&id).text();
    for words in [
        "The group admins gets the server role admin.",
        "Its 1 member holds it at once.",
        "Every member becomes an administrator.",
    ] {
        assert!(text.contains(words), "{words}: {text}");
    }
    assert_eq!(w.agree(&id, "admins").status, 303);
    assert_eq!(w.role_of_group("admins"), "admin");
    // The member holds what an administrator holds.
    let mia = token_of(&w.hub, &w.hub.cookie_of("mia"), "mia-1");
    let role = json!({ "kind": "space", "name": "mine", "permissions": ["space.open"] });
    let made = w.prepare_by(&mia, &json!({ "kind": "role_create", "role": role }));
    assert_eq!(made.status, 201, "{}", made.text());
}

/// DB-37: nobody leaves `admin` by a review of a group that gives it to
/// them, prepared or agreed to.
#[test]
fn an_administrator_by_a_group_does_not_lock_themselves_out_by_a_review_of_it() {
    let w = world_where_groups_hold_admin();
    let (cookie, token) = w.holder_of("adm2", "admin");
    w.hub.group("admins", &["adm2"]);
    w.set_group_role("admins", "admin");
    let changes = [
        json!({ "kind": "group_role", "name": "admins", "role": null }),
        json!({ "kind": "group_role", "name": "admins", "role": "publisher" }),
        json!({ "kind": "group_delete", "name": "admins" }),
    ];
    // While the account holds `admin` itself it may.
    let ids: Vec<String> = changes.iter().map(|c| w.prepared_by(&token, c)).collect();
    w.give_role("adm2", "viewer");
    for (change, id) in changes.iter().zip(&ids) {
        let failed = agree(&w.hub, &cookie, id, PASSWORD, "admins");
        assert_eq!(failed.status, 409, "{change}: {}", failed.text());
        assert_eq!(w.outcome(id), "user.self_lockout", "{change}");
        let reply = w.prepare_by(&token, change);
        assert_eq!(reply.status, 409, "{change}: {}", reply.text());
        assert_eq!(code_of(&reply), "user.self_lockout", "{change}");
    }
    assert_eq!(w.role_of_group("admins"), "admin");
}

/// One change of each of the four kinds of roles, with the name to type and
/// the permission it needs.
fn role_changes(w: &World) -> [(Value, &'static str, &'static str); 4] {
    w.make_deployer();
    let _ = w.hub.person("vwr", "viewer");
    w.hub.group("team", &["vwr"]);
    [
        (
            json!({ "kind": "role_create", "role": {
                "kind": "space", "name": "fresh", "permissions": ["space.open"]
            } }),
            "fresh",
            "server.roles.manage",
        ),
        (
            json!({
                "kind": "role_update", "role_kind": "space", "name": "deployer", "revision": 1,
                "update": { "permissions": ["space.open"] }
            }),
            "deployer",
            "server.roles.manage",
        ),
        (
            json!({ "kind": "role_delete", "role_kind": "space", "name": "deployer" }),
            "deployer",
            "server.roles.manage",
        ),
        (
            json!({ "kind": "group_role", "name": "team", "role": "viewer" }),
            "team",
            "server.groups.manage",
        ),
    ]
}

#[test]
fn the_reviews_of_roles_need_a_fresh_sign_in() {
    let w = world();
    let changes = role_changes(&w);
    for (mark, age, ok) in [
        ('a', Some(16 * MINUTE), false),
        ('b', None, false),
        ('c', Some(14 * MINUTE), true),
    ] {
        let cookie = cookie_aged(&w.hub, "admin", mark, age);
        let token = token_of(&w.hub, &cookie, &format!("t-{mark}"));
        for (change, _, _) in &changes {
            let reply = w.prepare_by(&token, change);
            if ok {
                assert_eq!(reply.status, 201, "{change}: {}", reply.text());
            } else {
                assert_eq!(reply.status, 403, "{change}: {}", reply.text());
                assert_eq!(code_of(&reply), "auth.fresh_signin_required", "{change}");
            }
        }
    }
}

#[test]
fn a_permission_lost_before_the_agreement_makes_none_of_the_changes_of_roles() {
    let w = world();
    let changes = role_changes(&w);
    let (cookie, token) = w.holder_of("adm2", "admin");
    let ids: Vec<String> = changes
        .iter()
        .map(|(change, _, _)| w.prepared_by(&token, change))
        .collect();
    w.give_role("adm2", "viewer");
    for ((change, name, perm), id) in changes.iter().zip(&ids) {
        let failed = agree(&w.hub, &cookie, id, PASSWORD, name);
        assert_eq!(failed.status, 403, "{change}: {}", failed.text());
        assert!(failed.text().contains(perm), "{change}: {}", failed.text());
        assert_eq!(w.outcome(id), "auth.forbidden", "{change}");
    }
    assert_eq!(w.role("space", "fresh"), Value::Null);
    assert_eq!(w.role("space", "deployer")["revision"], 1);
    assert_eq!(w.role_of_group("team"), Value::Null);
}

#[test]
fn a_page_lists_a_hundred_tokens_and_counts_the_rest() {
    let w = world();
    let _ = w.hub.person("pub-owner", "publisher");
    w.add_space("sales", openseat_types::project::Visibility::Private);
    w.make_deployer();
    for n in 0..101 {
        w.follower(&format!("t-{n:03}"), "deployer");
    }
    let delete = json!({ "kind": "role_delete", "role_kind": "space", "name": "deployer" });
    let id = w.prepared(delete.clone());
    let text = w.page(&id).text();
    assert!(text.contains("These 101 tokens are revoked: "), "{text}");
    assert!(text.contains(", and 1 more."), "{text}");
    assert_eq!(text.matches(" of admin").count(), 100, "{text}");
    // One more, beyond those the page lists, is seen by the count.
    w.follower("late", "deployer");
    w.refused_as_changed(&id, "deployer", "a delete after one more token");
    let id = w.prepared(delete);
    assert_eq!(w.agree(&id, "deployer").status, 303);
    let left = w.labels_of_tokens();
    assert!(
        !left.iter().any(|l| l.starts_with("t-") || l == "late"),
        "{left:?}"
    );
}

/// Who may delete an integration does not read the names of private spaces
/// from the page: the spaces they cannot open are a number.
#[test]
fn the_delete_of_an_integration_counts_the_spaces_the_person_cannot_open() {
    use openseat_store::model::Attachment;
    use openseat_types::api::hub_socket::AttachedAs;
    use openseat_types::project::Visibility;
    let w = world();
    let _ = w.hub.person("pub-owner", "publisher");
    w.make_integration("corp-git");
    let integration = w.integration("corp-git").unwrap();
    let admin = w.user("admin").unwrap();
    for (name, visibility) in [
        ("intranet", Visibility::AllUsers),
        ("sales", Visibility::Private),
        ("payroll", Visibility::Private),
    ] {
        let space = w.add_space(name, visibility);
        w.hub
            .runtime
            .block_on(w.hub.app.store.put_attachment(
                &Attachment {
                    space_id: space,
                    integration_id: integration.id,
                    attached_as: AttachedAs::Viewer,
                    attached_by: admin.id,
                    attached_at: 1,
                },
                w.owner_of(space),
            ))
            .unwrap();
    }
    w.make_role(&json!({
        "kind": "server", "name": "connector",
        "permissions": ["server.integrations.manage"]
    }));
    let (cookie, token) = w.holder_of("mgr", "connector");
    let id = w.prepared_by(
        &token,
        &json!({ "kind": "integration_delete", "name": "corp-git" }),
    );
    let text = w
        .hub
        .page(Some(&cookie), &format!("/auth/review/{id}"))
        .text();
    assert!(
        text.contains("the spaces intranet and 2 spaces you cannot open"),
        "{text}"
    );
    assert!(
        !text.contains("sales") && !text.contains("payroll"),
        "{text}"
    );
    // An administrator reads every name, and the comparison still sees all.
    let all = w.prepared(json!({ "kind": "integration_delete", "name": "corp-git" }));
    assert!(
        w.page(&all)
            .text()
            .contains("the spaces intranet, payroll, sales")
    );
    let done = agree(&w.hub, &cookie, &id, PASSWORD, "corp-git");
    assert_eq!(done.status, 303, "{}", done.text());
    assert!(w.integration("corp-git").is_none());
}

/// Makes the galaxy with this account as its owner.
fn galaxy_of(w: &World, name: &str, owner: &str) {
    let owner = w.user(owner).expect("the owner").id;
    let auth = &w.hub.app.auth;
    w.hub.runtime.block_on(async {
        let adm = auth.authenticate_bearer(&w.hub.admin, None).await.unwrap();
        let new = openseat_auth::galaxies::NewGalaxy {
            name: name.parse().unwrap(),
            title: None,
            description: None,
            owner: Some(owner),
        };
        auth.create_galaxy(&adm, new).await.unwrap();
    });
}

#[test]
fn a_galaxy_role_is_created_changed_and_deleted_by_reviews() {
    let w = world();
    let _ = w.hub.person("erin", "publisher");
    let _ = w.hub.person("pub-plain", "publisher");
    let id = w.prepared(json!({ "kind": "role_create", "role": {
        "kind": "galaxy", "name": "lead", "description": "Leads.",
        "permissions": ["galaxy.open"], "space_role": "viewer",
    } }));
    let text = w.page(&id).text();
    for words in [
        "The galaxy role lead is created.",
        "It holds galaxy.open: ",
        "It gives the space role viewer in every space of the galaxy, private ones too.",
    ] {
        assert!(text.contains(words), "{words}: {text}");
    }
    let done = w.agree(&id, "lead");
    assert_eq!(done.status, 303, "{}", done.text());
    let made = w.role("galaxy", "lead");
    assert_eq!(made["space_role"], "viewer", "{made}");

    // Someone holds it in a galaxy: the page says how many it reaches.
    galaxy_of(&w, "analytics", "erin");
    let path = "/api/v1/galaxies/analytics/members/user/pub-plain";
    let bearer = format!("Bearer {}", w.hub.admin);
    let put = common::http(
        w.hub.port,
        "PUT",
        &w.hub.host(),
        path,
        &[
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
            ("If-Match", "0"),
        ],
        Some(br#"{"role":"lead"}"#),
    );
    assert_eq!(put.status, 200, "{}", put.text());
    let change = |revision: &Value| {
        json!({
            "kind": "role_update", "role_kind": "galaxy", "name": "lead",
            "revision": revision,
            "update": { "permissions": ["galaxy.open", "galaxy.events.read"],
                        "space_role": null }
        })
    };
    let id = w.prepared(change(&made["revision"]));
    let text = w.page(&id).text();
    for words in [
        "It gains galaxy.events.read: ",
        "The role it gives in every space of the galaxy changes from the space role viewer to \
         none.",
        "It reaches 1 member in 1 galaxy.",
    ] {
        assert!(text.contains(words), "{words}: {text}");
    }
    let done = w.agree(&id, "lead");
    assert_eq!(done.status, 303, "{}", done.text());
    let changed = w.role("galaxy", "lead");
    assert_eq!(changed["space_role"], Value::Null, "{changed}");
    // The revision the person saw is the one that is changed.
    let old = w.prepare(change(&made["revision"]));
    assert_eq!(
        (old.status, code_of(&old).as_str()),
        (409, "conflict.revision")
    );

    let id = w.prepared(json!({
        "kind": "role_delete", "role_kind": "galaxy", "name": "lead", "replace_with": "member"
    }));
    let text = w.page(&id).text();
    let words = "The galaxy role member takes its place: 1 member in 1 galaxy move to it.";
    assert!(text.contains(words), "{text}");
    let done = w.agree(&id, "lead");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(w.role("galaxy", "lead"), Value::Null);
}

#[test]
fn a_member_who_comes_after_the_review_is_not_moved_by_it() {
    let w = world();
    let _ = w.hub.person("erin", "publisher");
    let _ = w.hub.person("pub-plain", "publisher");
    let role = json!({ "kind": "galaxy", "name": "lead", "permissions": ["galaxy.open"] });
    let made = w.admin_api("POST", "/api/v1/roles", Some(&role.to_string()));
    assert_eq!(made.status, 201, "{}", made.text());
    galaxy_of(&w, "analytics", "erin");
    let id = w.prepared(json!({
        "kind": "role_delete", "role_kind": "galaxy", "name": "lead", "replace_with": "member"
    }));
    assert!(
        w.page(&id)
            .text()
            .contains("No member of a galaxy holds it.")
    );
    let plain = w.user("pub-plain").unwrap().id;
    let app = &w.hub.app;
    w.hub.runtime.block_on(async {
        use openseat_store::repo::GalaxyRepo;
        let auth = &app.auth;
        let adm = auth.authenticate_bearer(&w.hub.admin, None).await.unwrap();
        let galaxy = app
            .store
            .galaxy_by_name("analytics")
            .await
            .unwrap()
            .unwrap();
        let member = openseat_store::model::Principal::User(plain);
        auth.put_galaxy_member(&adm, galaxy.id, member, "lead", 0)
            .await
            .unwrap();
    });
    let refused = w.agree(&id, "lead");
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(w.role("galaxy", "lead")["name"], "lead");
}

#[test]
fn a_disable_that_leaves_a_galaxy_without_an_owner_says_so() {
    let w = world();
    let _ = w.hub.person("erin", "publisher");
    galaxy_of(&w, "analytics", "erin");
    let id = w.prepared(json!({ "kind": "user_disable", "name": "erin" }));
    let done = w.agree(&id, "erin");
    assert_eq!(done.status, 200, "{}", done.text());
    let text = done.text();
    assert!(text.contains("The changes were made."), "{text}");
    assert!(
        text.contains("1 galaxy now has no owner: analytics."),
        "{text}"
    );
    assert!(w.user("erin").unwrap().disabled);
    assert_eq!(w.row(&id).outcome.as_deref(), Some("done"));
    // An account that leaves none behind goes back to the dashboard.
    let id = w.prepared(json!({ "kind": "user_enable", "name": "erin" }));
    assert_eq!(w.agree(&id, "erin").status, 303);
}
