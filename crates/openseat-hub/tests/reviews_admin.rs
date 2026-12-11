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
use openseat_store::repo::{GroupRepo, ReviewRepo, SessionRepo, UserRepo};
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
