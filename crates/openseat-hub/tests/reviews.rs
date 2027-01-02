//! Dashboard piece D3a3: reviews. A change the dashboard's token may not
//! make is prepared with it, read and agreed to on a page of the Hub's own,
//! and made by the Hub as the person, by their session (design
//! `dashboard.md`, §5; decisions DB-5, DB-17 to DB-24).
//!
//! Host names are made up, under a reserved test domain: the Hub is
//! `localhost`, spaces are under `apps.test`, the dashboard is `dash.test`.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use common::Reply;
use openseat_auth::dashboard::challenge_of;
use openseat_store::repo::{ReviewRepo, SessionRepo};
use openseat_types::project::Visibility;
use plain_hub::{PlainHub, T0};
use serde_json::{Value, json};

const ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.test\"\n";

fn dash_origin(hub: &PlainHub) -> String {
    format!("http://dash.test:{}", hub.port)
}

fn secret() -> String {
    format!("{:0>43}", "secret-1")
}

/// A token of the dashboard for the browser with `cookie`.
fn token_of(hub: &PlainHub, cookie: &str) -> String {
    let s = secret();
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

/// A request of the dashboard's page with its token.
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

/// The browser presses the button of a review's page; of a strong review
/// (one whose page asks for the password and the name) it gives both.
fn agree(hub: &PlainHub, cookie: &str, id: &str) -> Reply {
    let page = hub.page(Some(cookie), &format!("/auth/review/{id}"));
    if page.text().contains("name=\"confirm\"") {
        return agree_strong(hub, cookie, id, PASSWORD, "report");
    }
    agree_bare(hub, cookie, id)
}

/// The button alone, as a review of the first strength has it.
fn agree_bare(hub: &PlainHub, cookie: &str, id: &str) -> Reply {
    let origin = hub.origin();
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
        Some(b""),
    )
}

struct World {
    hub: PlainHub,
    alice: plain_hub::Person,
    token: String,
}

/// A Hub with the dashboard on, alice who owns the space `report`, and a
/// dashboard token of hers.
fn world() -> World {
    world_of(ON)
}

/// The same, with the configuration `config`.
fn world_of(config: &str) -> World {
    let hub = PlainHub::start(config);
    let alice = hub.person("alice", "publisher");
    hub.add_space(
        "report",
        "alice",
        Visibility::Private,
        None,
        "fastapi",
        T0 + 1,
    );
    let token = token_of(&hub, &alice.cookie);
    World { hub, alice, token }
}

impl World {
    fn prepare(&self, changes: Value) -> Reply {
        let body = json!({ "space": "report", "changes": changes, "return_to": "/spaces/report" });
        call(
            &self.hub,
            "POST",
            "/api/v1/reviews",
            &self.token,
            Some(&body),
        )
    }

    fn prepared(&self, changes: Value) -> String {
        let reply = self.prepare(changes);
        assert_eq!(reply.status, 201, "{}", reply.text());
        reply.json()["id"].as_str().unwrap().to_owned()
    }

    fn page(&self, id: &str) -> Reply {
        self.hub
            .page(Some(&self.alice.cookie), &format!("/auth/review/{id}"))
    }

    fn review(&self, id: &str) -> Reply {
        call(
            &self.hub,
            "GET",
            &format!("/api/v1/reviews/{id}"),
            &self.token,
            None,
        )
    }

    fn space(&self) -> Value {
        let reply = self.hub.api(
            "GET",
            "/api/v1/spaces/report",
            Some(&self.alice.token),
            None,
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    }

    /// Alice changes the space with her own token, as another person
    /// could while a review waits.
    fn patch(&self, body: &Value) -> Reply {
        let revision = self.space()["revision"].as_i64().unwrap().to_string();
        let reply = common::http(
            self.hub.port,
            "PATCH",
            &self.hub.host(),
            "/api/v1/spaces/report",
            &[
                ("Authorization", &format!("Bearer {}", self.alice.token)),
                ("Content-Type", "application/json"),
                ("If-Match", &revision),
            ],
            Some(body.to_string().as_bytes()),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply
    }

    fn row(&self, id: &str) -> openseat_store::model::Review {
        self.hub
            .runtime
            .block_on(self.hub.app.store.review(id))
            .unwrap()
            .unwrap()
    }

    fn secrets(&self) -> Vec<String> {
        let reply = self.hub.api(
            "GET",
            "/api/v1/spaces/report/secrets",
            Some(&self.alice.token),
            None,
        );
        reply.json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect()
    }
}

const SET_SIZE: fn(u32) -> Value =
    |n| json!([{ "kind": "settings", "settings": { "capacity": { "max_instances": n } } }]);

#[test]
fn a_setting_is_prepared_read_on_the_page_agreed_to_and_made_by_the_session() {
    let w = world();
    let id = w.prepared(SET_SIZE(3));

    // The dashboard reads it: waiting, with the page to send the browser to.
    let review = w.review(&id).json();
    assert_eq!(review["state"], "waiting");
    assert_eq!(review["page"], format!("/auth/review/{id}"));

    // The page, in the Hub's words.
    let page = w.page(&id);
    assert_eq!(page.status, 200, "{}", page.text());
    let text = page.text();
    assert!(text.contains("report"), "{text}");
    assert!(
        text.contains("The setting capacity.max_instances changes from the default to 3."),
        "{text}"
    );
    assert!(text.contains("Make these changes"), "{text}");
    assert!(!text.contains("<script"), "{text}");
    // Nothing was changed by reading it.
    assert_eq!(
        w.space()["settings"]["capacity"]["max_instances"],
        Value::Null
    );

    // The button: the changes are made, and the browser goes back to the
    // dashboard at the path the review named.
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(
        done.header("location").unwrap(),
        format!("{}/spaces/report", dash_origin(&w.hub))
    );
    assert_eq!(w.space()["settings"]["capacity"]["max_instances"], 3);
    assert_eq!(w.review(&id).json()["state"], "done");
}

#[test]
fn a_secret_is_set_and_deleted_and_its_value_is_never_kept_in_the_clear() {
    let w = world();
    let value = "correct-horse-battery-staple";
    let id = w.prepared(json!([
        { "kind": "secret_set", "name": "API_KEY", "value": value }
    ]));
    // Not in the row, not on the page, not in the answer.
    let row = w
        .hub
        .runtime
        .block_on(w.hub.app.store.review(&id))
        .unwrap()
        .unwrap();
    assert!(!row.changes.contains(value), "{}", row.changes);
    let page = w.page(&id).text();
    assert!(!page.contains(value), "{page}");
    assert!(page.contains("The secret API_KEY is added"), "{page}");
    assert!(page.contains("Its value is not shown here"), "{page}");

    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    // The change that sets a secret runs in the deployer.
    let mut tries = 0;
    while !w.secrets().contains(&"API_KEY".to_owned()) && tries < 50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        tries += 1;
    }
    assert_eq!(w.secrets(), ["API_KEY"]);

    let id = w.prepared(json!([{ "kind": "secret_delete", "name": "API_KEY" }]));
    assert!(
        w.page(&id)
            .text()
            .contains("The secret API_KEY is deleted.")
    );
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    let mut tries = 0;
    while w.secrets().contains(&"API_KEY".to_owned()) && tries < 50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        tries += 1;
    }
    assert!(w.secrets().is_empty());
}

#[test]
fn a_review_is_used_once() {
    let w = world();
    let id = w.prepared(SET_SIZE(2));
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    let again = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(again.status, 409, "{}", again.text());
    // The page of a used review has no button.
    let page = w.page(&id);
    assert_eq!(page.status, 409);
    assert!(!page.text().contains("Make these changes"));
    // Changed back by hand, the review still makes nothing.
    let patch = json!({ "settings": { "capacity": { "max_instances": 9 } } }).to_string();
    let revision = w.space()["revision"].as_i64().unwrap().to_string();
    let reply = common::http(
        w.hub.port,
        "PATCH",
        &w.hub.host(),
        "/api/v1/spaces/report",
        &[
            ("Authorization", &format!("Bearer {}", w.alice.token)),
            ("Content-Type", "application/json"),
            ("If-Match", &revision),
        ],
        Some(patch.as_bytes()),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 409);
    assert_eq!(w.space()["settings"]["capacity"]["max_instances"], 9);
}

#[test]
fn a_review_that_ran_out_makes_nothing() {
    let w = world();
    let id = w.prepared(SET_SIZE(2));
    // The same review, with its time past.
    let mut row = w
        .hub
        .runtime
        .block_on(w.hub.app.store.review(&id))
        .unwrap()
        .unwrap();
    let now = w.hub.app.now();
    row.id = "expired-one".to_owned();
    row.created_at = now - 400_000;
    row.expires_at = now - 100_000;
    assert!(
        w.hub
            .runtime
            .block_on(w.hub.app.store.insert_review(&row, 5, now))
            .unwrap()
    );
    let page = w
        .hub
        .page(Some(&w.alice.cookie), "/auth/review/expired-one");
    assert_eq!(page.status, 410, "{}", page.text());
    assert!(!page.text().contains("Make these changes"));
    let done = agree(&w.hub, &w.alice.cookie, "expired-one");
    assert_eq!(done.status, 410, "{}", done.text());
    assert_eq!(
        w.space()["settings"]["capacity"]["max_instances"],
        Value::Null
    );
    assert_eq!(w.review("expired-one").json()["state"], "expired");
}

#[test]
fn another_session_cannot_read_or_use_it() {
    let w = world();
    let id = w.prepared(SET_SIZE(2));
    // Alice in another browser: her session, but not the one that prepared
    // the review.
    let other = w.hub.cookie_of("alice");
    assert_ne!(other, w.alice.cookie);
    let page = w.hub.page(Some(&other), &format!("/auth/review/{id}"));
    assert_eq!(page.status, 404, "{}", page.text());
    assert_eq!(agree(&w.hub, &other, &id).status, 404);
    // Nor another person's token: bob's dashboard cannot read it.
    let bob = w.hub.person("bob", "publisher");
    let bob_token = token_of(&w.hub, &bob.cookie);
    let reply = call(
        &w.hub,
        "GET",
        &format!("/api/v1/reviews/{id}"),
        &bob_token,
        None,
    );
    assert_eq!(reply.status, 404, "{}", reply.text());
    // Nobody signed in is sent to sign in.
    let page = w.hub.page(None, &format!("/auth/review/{id}"));
    assert_eq!(page.status, 303);
    assert!(
        page.header("location")
            .unwrap()
            .starts_with("/auth/signin?return=")
    );
    assert_eq!(w.review(&id).json()["state"], "waiting");
}

#[test]
fn a_space_that_changed_since_is_refused_and_nothing_is_done() {
    let w = world();
    let id = w.prepared(json!([
        { "kind": "settings", "settings": { "capacity": { "max_instances": 4 } } },
        { "kind": "secret_set", "name": "KEY", "value": "v" }
    ]));
    // Someone changes the space meanwhile.
    let patch = json!({ "title": "A new title" }).to_string();
    let revision = w.space()["revision"].as_i64().unwrap().to_string();
    let reply = common::http(
        w.hub.port,
        "PATCH",
        &w.hub.host(),
        "/api/v1/spaces/report",
        &[
            ("Authorization", &format!("Bearer {}", w.alice.token)),
            ("Content-Type", "application/json"),
            ("If-Match", &revision),
        ],
        Some(patch.as_bytes()),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());

    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert!(done.text().contains("changed after this review"));
    assert_eq!(
        w.space()["settings"]["capacity"]["max_instances"],
        Value::Null
    );
    assert!(w.secrets().is_empty());
    let review = w.review(&id).json();
    assert_eq!(review["state"], "failed");
    assert_eq!(review["error"], "review.object_changed");
}

#[test]
fn a_review_never_makes_the_session_recently_signed_in() {
    // A session that signed in without proof (no `signed_in_at`).
    let hub = PlainHub::start(ON);
    hub.person("carol", "publisher");
    hub.add_space(
        "report",
        "carol",
        Visibility::Private,
        None,
        "fastapi",
        T0 + 1,
    );
    let cookie = unproven_cookie(&hub, "carol");
    let token = token_of(&hub, &cookie);
    let body = json!({
        "space": "report", "return_to": "/", "changes": SET_SIZE(2)
    });
    let made = call(&hub, "POST", "/api/v1/reviews", &token, Some(&body));
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    let session_value = "u".repeat(43);
    let signed_in = || {
        hub.runtime.block_on(async {
            hub.app
                .store
                .session_by_hash(&openseat_secrets::token_hash(&session_value))
                .await
                .unwrap()
                .unwrap()
                .signed_in_at
        })
    };
    assert_eq!(signed_in(), None);
    assert_eq!(agree(&hub, &cookie, &id).status, 303);
    // The change was made, and the session is as unproven as it was.
    assert_eq!(signed_in(), None);
    let session = hub.runtime.block_on(async {
        hub.app
            .store
            .session_by_hash(&openseat_secrets::token_hash(&session_value))
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(session.signed_in_at, None);
    // And the session can still be asked to agree again: nothing about it
    // changed, so a second review is as unproven as the first.
    let again = json!({ "space": "report", "return_to": "/", "changes": SET_SIZE(5) });
    let made = call(&hub, "POST", "/api/v1/reviews", &token, Some(&again));
    assert_eq!(made.status, 201, "{}", made.text());
    assert_eq!(signed_in(), None);
}

fn unproven_cookie(hub: &PlainHub, name: &str) -> String {
    use openseat_auth::session::CookieKind;
    use openseat_store::model::Session;
    use openseat_store::repo::UserRepo;
    use openseat_types::id::SessionId;
    let value = "u".repeat(43);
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
            signed_in_at: None,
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

#[test]
fn what_has_no_words_is_refused_by_name_and_no_review_is_made() {
    let w = world();
    // A schedule has its own route, and a variant's settings have no words:
    // the update of a space refuses them, by name, as the ordinary route
    // does.
    for (settings, named) in [
        (
            json!({ "job": { "schedule": "0 * * * *" } }),
            "job.schedule",
        ),
        (json!({ "job": { "timezone": "UTC" } }), "job.timezone"),
        (json!({ "variants": { "x": { "params": {} } } }), "variants"),
    ] {
        let reply = w.prepare(json!([{ "kind": "settings", "settings": settings }]));
        assert_eq!(reply.status, 400, "{settings}: {}", reply.text());
        assert_eq!(code_of(&reply), "settings.invalid", "{settings}");
        assert!(reply.text().contains(named), "{}", reply.text());
    }
    // Unsetting a key with no words is a change of it as well.
    let reply = w.prepare(json!([{ "kind": "settings", "unset": ["job.schedule"] }]));
    assert_ne!(reply.status, 201, "{}", reply.text());
    // A kind with no words at all cannot even be named.
    for kind in [
        "owner",
        "visibility",
        "custom_domain",
        "user",
        "integration",
        "title",
    ] {
        let reply = w.prepare(json!([{ "kind": kind }]));
        assert_eq!(reply.status, 400, "{kind}: {}", reply.text());
    }
    // A change that changes nothing is no review.
    let reply = w.prepare(json!([{ "kind": "settings", "settings": {} }]));
    assert_eq!(reply.status, 400, "{}", reply.text());
    // A mixed review with one change that has no words has none at all.
    let reply = w.prepare(json!([
        { "kind": "secret_set", "name": "OK", "value": "v" },
        { "kind": "settings", "settings": { "job": { "schedule": "0 * * * *" } } }
    ]));
    assert_eq!(reply.status, 400, "{}", reply.text());
    // None was stored.
    assert!(
        w.hub
            .runtime
            .block_on(w.hub.app.store.delete_expired_reviews(i64::MAX))
            .unwrap()
            == 0
    );
}

#[test]
fn a_secret_name_is_checked_and_odd_characters_are_made_visible() {
    let w = world();
    for bad in ["", "1A", "A-B", "A B", "A\u{202e}B", &"A".repeat(201)] {
        let reply = w.prepare(json!([{ "kind": "secret_set", "name": bad, "value": "v" }]));
        assert_eq!(reply.status, 400, "{bad:?}: {}", reply.text());
    }
    assert_eq!(
        openseat_hub::api::reviews::visible("a\u{202e}b\\c"),
        "a\\u{202e}b\\\\c"
    );
}

#[test]
fn the_limits_hold() {
    let w = world();
    // Twenty-one changes.
    let many: Vec<Value> = (0..21)
        .map(|n| json!({ "kind": "secret_delete", "name": format!("S{n}") }))
        .collect();
    assert_eq!(w.prepare(json!(many)).status, 400);
    let none: Vec<Value> = Vec::new();
    assert_eq!(w.prepare(json!(none)).status, 400);
    let twenty: Vec<Value> = (0..20)
        .map(|n| json!({ "kind": "secret_delete", "name": format!("S{n}") }))
        .collect();
    assert_eq!(w.prepare(json!(twenty)).status, 201);

    // A return outside the dashboard's own address.
    for bad in [
        "https://evil.example/",
        "//evil.example",
        "/a/../b",
        "/a?x=1",
        "/a#x",
        "spaces",
        "",
    ] {
        let body = json!({
            "space": "report", "return_to": bad,
            "changes": [{ "kind": "secret_delete", "name": "S" }]
        });
        let reply = call(&w.hub, "POST", "/api/v1/reviews", &w.token, Some(&body));
        assert_eq!(reply.status, 400, "{bad:?}: {}", reply.text());
    }

    // The sixth waiting one, of five (one was made above).
    for _ in 0..4 {
        w.prepared(SET_SIZE(2));
    }
    let sixth = w.prepare(SET_SIZE(2));
    assert_eq!(sixth.status, 429, "{}", sixth.text());
    assert_eq!(code_of(&sixth), "review.too_many");
}

#[test]
fn it_ends_with_its_session_and_a_person_with_no_role_cannot_prepare_one() {
    let w = world();
    let id = w.prepared(SET_SIZE(2));
    // Signing out ends the session, its dashboard tokens and its reviews.
    let origin = w.hub.origin();
    let out = common::http(
        w.hub.port,
        "POST",
        &w.hub.host(),
        "/auth/signout",
        &[
            ("Cookie", &w.alice.cookie),
            ("Origin", &origin),
            ("Sec-Fetch-Site", "same-origin"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(b""),
    );
    assert!(out.status == 303 || out.status == 302, "{}", out.status);
    assert!(
        w.hub
            .runtime
            .block_on(w.hub.app.store.review(&id))
            .unwrap()
            .is_none()
    );
    assert_eq!(w.review(&id).status, 401);

    // Someone who may not change the space cannot prepare a review of it.
    let eve = w.hub.person("eve", "publisher");
    let eve_token = token_of(&w.hub, &eve.cookie);
    let body = json!({
        "space": "report", "return_to": "/", "changes": SET_SIZE(2)
    });
    let reply = call(&w.hub, "POST", "/api/v1/reviews", &eve_token, Some(&body));
    assert!(
        reply.status == 403 || reply.status == 404,
        "{}",
        reply.text()
    );
}

#[test]
fn only_the_dashboards_token_prepares_a_review() {
    let w = world();
    let body = json!({
        "space": "report", "return_to": "/", "changes": SET_SIZE(2)
    })
    .to_string();
    let reply = w
        .hub
        .api("POST", "/api/v1/reviews", Some(&w.alice.token), Some(&body));
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code_of(&reply), "auth.review_required");
    // And the dashboard's own token still may not make the change itself.
    let reply = call(
        &w.hub,
        "PUT",
        "/api/v1/spaces/report/secrets/KEY",
        &w.token,
        Some(&json!({ "value": "v" })),
    );
    assert_eq!(reply.status, 403);
    assert_eq!(code_of(&reply), "auth.review_required");
}

#[test]
fn a_key_at_its_current_value_is_not_stored_and_puts_nothing_back() {
    // DB-26 (1): a review stores and makes what its page shows. The strong
    // key `launch.command` is at its current value in the patch, so it is
    // not shown and not stored.
    let w = world();
    w.patch(&json!({ "settings": { "launch": { "command": ["serve", "a"] } } }));
    let id = w.prepared(json!([{
        "kind": "settings",
        "settings": {
            "launch": { "command": ["serve", "a"] },
            "capacity": { "max_instances": 3 }
        }
    }]));
    let row = w.row(&id);
    assert!(!row.changes.contains("command"), "{}", row.changes);
    assert!(!row.changes.contains("serve"), "{}", row.changes);
    let page = w.page(&id).text();
    assert!(page.contains("capacity.max_instances"), "{page}");
    assert!(!page.contains("launch.command"), "{page}");

    // Another person changes the command meanwhile: the review makes
    // nothing, and the command stays theirs.
    w.patch(&json!({ "settings": { "launch": { "command": ["serve", "b"] } } }));
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(
        w.space()["settings"]["launch"]["command"],
        json!(["serve", "b"])
    );
    assert_eq!(
        w.space()["settings"]["capacity"]["max_instances"],
        Value::Null
    );
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
}

#[test]
fn a_review_without_a_change_in_between_leaves_the_strong_keys_alone() {
    let w = world();
    w.patch(&json!({ "settings": { "launch": { "command": ["serve", "a"] } } }));
    let id = w.prepared(json!([{
        "kind": "settings",
        "settings": {
            "launch": { "command": ["serve", "a"] },
            "capacity": { "max_instances": 3 }
        }
    }]));
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    let space = w.space();
    assert_eq!(space["settings"]["capacity"]["max_instances"], 3);
    assert_eq!(
        space["settings"]["launch"]["command"],
        json!(["serve", "a"])
    );
}

#[test]
fn the_settings_of_a_review_are_one_update() {
    // DB-26 (2): one update, so one new revision, whatever the number of
    // changes of settings.
    let w = world();
    let before = w.space()["revision"].as_i64().unwrap();
    let id = w.prepared(json!([
        { "kind": "settings", "settings": { "capacity": { "max_instances": 3 } } },
        { "kind": "settings", "settings": { "retention": { "versions_kept": 5 } } }
    ]));
    let page = w.page(&id).text();
    assert!(page.contains("capacity.max_instances"), "{page}");
    assert!(page.contains("retention.versions_kept"), "{page}");
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    let space = w.space();
    assert_eq!(space["settings"]["capacity"]["max_instances"], 3);
    assert_eq!(space["settings"]["retention"]["versions_kept"], 5);
    assert_eq!(space["revision"].as_i64().unwrap(), before + 1);
}

#[test]
fn a_key_or_a_secret_named_twice_is_refused_when_the_review_is_prepared() {
    // DB-26 (4).
    let w = world();
    let twice = w.prepare(json!([
        { "kind": "settings", "settings": { "capacity": { "max_instances": 3 } } },
        { "kind": "settings", "settings": { "capacity": { "max_instances": 4 } } }
    ]));
    assert_eq!(twice.status, 400, "{}", twice.text());
    let set_and_unset = w.prepare(json!([
        { "kind": "settings", "settings": { "capacity": { "max_instances": 3 } } },
        { "kind": "settings", "unset": ["capacity.max_instances"] }
    ]));
    assert_eq!(set_and_unset.status, 400, "{}", set_and_unset.text());
    let secrets = w.prepare(json!([
        { "kind": "secret_set", "name": "K", "value": "1" },
        { "kind": "secret_delete", "name": "K" }
    ]));
    assert_eq!(secrets.status, 400, "{}", secrets.text());
}

#[test]
fn a_secret_that_appeared_since_the_review_refuses_it_and_nothing_is_made() {
    // DB-26 (3): the review noted the names the space had.
    let w = world();
    let id = w.prepared(json!([
        { "kind": "settings", "settings": { "capacity": { "max_instances": 3 } } },
        { "kind": "secret_set", "name": "KEY", "value": "from-the-review" }
    ]));
    let put = w.hub.api(
        "PUT",
        "/api/v1/spaces/report/secrets/KEY",
        Some(&w.alice.token),
        Some(&json!({ "value": "from-someone-else" }).to_string()),
    );
    assert!(put.status < 300, "{}", put.text());
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(
        w.space()["settings"]["capacity"]["max_instances"],
        Value::Null
    );
    let review = w.review(&id).json();
    assert_eq!(review["state"], "failed");
    assert_eq!(review["error"], "review.object_changed");
    assert_eq!(review["changes_made"], 0);
    assert_eq!(review["changes_total"], 2);
}

#[test]
fn a_review_that_stopped_part_way_says_what_was_made() {
    // DB-26 (5): the settings are made, then the deletion of a secret the
    // space has not is refused; the page and the answer say so.
    let w = world();
    let id = w.prepared(json!([
        { "kind": "settings", "settings": { "capacity": { "max_instances": 3 } } },
        { "kind": "secret_delete", "name": "NOT_THERE" }
    ]));
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert!(done.status >= 400, "{}", done.text());
    let text = done.text();
    assert!(text.contains("Made before it stopped"), "{text}");
    assert!(text.contains("capacity.max_instances"), "{text}");
    assert!(text.contains("Not made"), "{text}");
    assert_eq!(w.space()["settings"]["capacity"]["max_instances"], 3);
    let review = w.review(&id).json();
    assert_eq!(review["state"], "failed");
    assert_eq!(review["changes_made"], 1);
    assert_eq!(review["changes_total"], 2);
    // The page of a used review says it too.
    let page = w.page(&id);
    assert!(
        page.text().contains("1 of the 2 lines above were made"),
        "{}",
        page.text()
    );
}

/// The same review, as another row, with times of its own.
fn clone_row(w: &World, id: &str, new_id: &str, created: i64, expires: i64) {
    let mut row = w.row(id);
    row.id = new_id.to_owned();
    row.created_at = created;
    row.expires_at = expires;
    let now = w.hub.app.now();
    assert!(
        w.hub
            .runtime
            .block_on(w.hub.app.store.insert_review(&row, 50, now))
            .unwrap()
    );
}

#[test]
fn a_sealed_value_is_emptied_when_the_review_runs_out() {
    // DB-26 (6): not at a later sweep. Whoever looks at the review after
    // its time empties it, and so does the sweep of the store.
    let w = world();
    let id = w.prepared(json!([{ "kind": "secret_set", "name": "K", "value": "sealed-text" }]));
    assert!(w.row(&id).changes.contains("sealed"));
    let now = w.hub.app.now();
    clone_row(&w, &id, "ran-out-a", now - 400_000, now - 100_000);
    clone_row(&w, &id, "ran-out-b", now - 400_000, now - 100_000);
    assert_ne!(w.row("ran-out-a").changes, "[]");
    // The page of one, and the answer of the API for the other.
    let page = w.hub.page(Some(&w.alice.cookie), "/auth/review/ran-out-a");
    assert_eq!(page.status, 410, "{}", page.text());
    assert_eq!(w.row("ran-out-a").changes, "[]");
    assert_eq!(w.review("ran-out-b").json()["state"], "expired");
    assert_eq!(w.row("ran-out-b").changes, "[]");
    // The review that waits keeps its changes.
    assert_ne!(w.row(&id).changes, "[]");
}

#[test]
fn a_review_that_was_used_and_not_finished_is_running() {
    // DB-26 (6): a state of its own, not "waiting".
    let w = world();
    let id = w.prepared(SET_SIZE(2));
    let session = w.row(&id).session_id;
    let used = w
        .hub
        .runtime
        .block_on(w.hub.app.store.use_review(&id, session, w.hub.app.now()))
        .unwrap();
    assert!(used.is_some());
    assert_eq!(w.review(&id).json()["state"], "running");
    let page = w.page(&id);
    assert_eq!(page.status, 409);
    assert!(page.text().contains("being made"), "{}", page.text());
}

#[test]
fn the_page_names_the_space_by_name_kind_and_id() {
    // DB-26 (8).
    let w = world();
    let id = w.prepared(SET_SIZE(2));
    let text = w.page(&id).text();
    let space_id = w.row(&id).space_id.to_string();
    assert!(text.contains("report"), "{text}");
    assert!(text.contains(&space_id), "{text}");
    assert!(text.contains("kind:"), "{text}");
}

#[test]
fn with_the_dashboard_off_no_review_is_shown_confirmed_or_read() {
    // DB-26 (7): a review left from before is as good as none. The row is
    // made for a session of a Hub that has the dashboard off.
    let on = world();
    let id = on.prepared(SET_SIZE(2));
    let row = on.row(&id);
    drop(on);

    let hub = PlainHub::start("");
    hub.person("alice", "publisher");
    hub.add_space(
        "report",
        "alice",
        Visibility::Private,
        None,
        "fastapi",
        T0 + 1,
    );
    let (cookie, session) = hub.sign_in_of("alice");
    let space = hub
        .runtime
        .block_on(openseat_store::repo::SpaceRepo::space_by_name(
            &hub.app.store,
            "report",
        ))
        .unwrap()
        .unwrap();
    let mut mine = row;
    mine.id = "left-over".to_owned();
    mine.space_id = space.id;
    mine.space_revision = space.revision;
    mine.session_id = session;
    mine.user_id = space.owner.user().unwrap();
    let now = hub.app.now();
    mine.created_at = now;
    mine.expires_at = now + 300_000;
    assert!(
        hub.runtime
            .block_on(hub.app.store.insert_review(&mine, 5, now))
            .unwrap()
    );
    let page = hub.page(Some(&cookie), "/auth/review/left-over");
    assert_eq!(page.status, 404, "{}", page.text());
    let done = agree(&hub, &cookie, "left-over");
    assert_eq!(done.status, 404, "{}", done.text());
    assert_eq!(
        hub.runtime
            .block_on(hub.app.store.review("left-over"))
            .unwrap()
            .unwrap()
            .used_at,
        None
    );
}

// ---- D3a4: the strong kind of review ------------------------------------

/// The browser presses the button of a strong review's page, with what the
/// page's form sends.
fn agree_strong(hub: &PlainHub, cookie: &str, id: &str, password: &str, confirm: &str) -> Reply {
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

const PASSWORD: &str = plain_hub::PASSWORD;

fn strong_launch() -> Value {
    json!([{ "kind": "settings", "settings": { "launch": { "command": ["sh", "-c", "id"] } } }])
}

#[test]
fn a_strong_review_asks_for_the_password_and_the_name_and_a_mistake_burns_nothing() {
    let w = world();
    let id = w.prepared(strong_launch());
    assert_eq!(w.review(&id).json()["strength"], "strong");
    let page = w.page(&id).text();
    assert!(page.contains("name=\"password\""), "{page}");
    assert!(page.contains("name=\"confirm\""), "{page}");
    assert!(
        page.contains("The setting launch.command changes"),
        "{page}"
    );
    assert!(!page.contains("<script"), "{page}");

    // The button alone, as a review of the first strength has it, does
    // nothing.
    let bare = agree_bare(&w.hub, &w.alice.cookie, &id);
    assert_eq!(bare.status, 400, "{}", bare.text());
    // The wrong name, the wrong password: each is refused and the review
    // is as it was.
    let name = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "other");
    assert_eq!(name.status, 400, "{}", name.text());
    let wrong = agree_strong(&w.hub, &w.alice.cookie, &id, "not it", "report");
    assert!(
        wrong.status == 401 || wrong.status == 403,
        "{}",
        wrong.text()
    );
    assert_eq!(w.review(&id).json()["state"], "waiting");
    assert!(w.space()["settings"]["launch"]["command"].is_null());

    // Both right: made.
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "report");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(
        w.space()["settings"]["launch"]["command"],
        json!(["sh", "-c", "id"])
    );
    assert_eq!(w.review(&id).json()["state"], "done");
}

#[test]
fn a_strong_review_makes_neither_the_session_nor_a_token_recently_signed_in() {
    let w = world();
    // A session that did not sign in by proof (as one through a provider
    // that does not ask again): it has no "signed in at".
    let cookie = unproven_cookie(&w.hub, "alice");
    let value = "u".repeat(43);
    let read = || {
        w.hub.runtime.block_on(async {
            w.hub
                .app
                .store
                .session_by_hash(&openseat_secrets::token_hash(&value))
                .await
                .unwrap()
                .unwrap()
        })
    };
    assert_eq!(read().signed_in_at, None);
    let token = token_of(&w.hub, &cookie);
    let body = json!({ "space": "report", "changes": strong_launch(), "return_to": "/" });
    let made = call(&w.hub, "POST", "/api/v1/reviews", &token, Some(&body));
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    let done = agree_strong(&w.hub, &cookie, &id, PASSWORD, "report");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(
        w.space()["settings"]["launch"]["command"],
        json!(["sh", "-c", "id"])
    );
    // The proof left the session as it was, so a change that asks for a
    // sign-in in person is still refused to the dashboard's token and to
    // a later review of the first strength.
    assert_eq!(read().signed_in_at, None);
    let again = json!({ "space": "report", "return_to": "/", "changes": SET_SIZE(4) });
    let made = call(&w.hub, "POST", "/api/v1/reviews", &token, Some(&again));
    assert_eq!(made.status, 201, "{}", made.text());
    assert_eq!(read().signed_in_at, None);

    // Another strong change, tried without a proof, is refused: the first
    // review left nothing behind that a second could use (DB-5).
    let second = json!({
        "space": "report", "return_to": "/",
        "changes": [{ "kind": "settings", "settings": { "launch": { "command": ["sh", "-c", "ls"] } } }]
    });
    let made = call(&w.hub, "POST", "/api/v1/reviews", &token, Some(&second));
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    // The button alone, and the name with no password.
    assert_eq!(agree_bare(&w.hub, &cookie, &id).status, 400);
    let no_password = agree_strong(&w.hub, &cookie, &id, "", "report");
    assert!(
        [400, 401, 403].contains(&no_password.status),
        "{}",
        no_password.text()
    );
    assert_eq!(
        w.space()["settings"]["launch"]["command"],
        json!(["sh", "-c", "id"]),
        "the second change was not made"
    );
    assert_eq!(read().signed_in_at, None);
    // A call of the API that needs a sign-in in person is refused too:
    // the review made neither the session nor a token recently signed in.
    // (A token made with `tokens create` carries no recent sign-in.)
    let made = w.hub.api(
        "POST",
        "/api/v1/tokens",
        Some(&w.alice.token),
        Some(r#"{"label":"plain","scopes":["read","deploy"]}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let plain = made.json()["value"].as_str().unwrap().to_owned();
    let revision = w.space()["revision"].as_i64().unwrap().to_string();
    let direct = common::http(
        w.hub.port,
        "PATCH",
        &w.hub.host(),
        "/api/v1/spaces/report",
        &[
            ("Authorization", &format!("Bearer {plain}")),
            ("Content-Type", "application/json"),
            ("If-Match", &revision),
        ],
        Some(json!({ "self_access": true }).to_string().as_bytes()),
    );
    assert_eq!(direct.status, 403, "{}", direct.text());
    assert_eq!(code_of(&direct), "auth.recent_signin_required");
}

#[test]
fn a_strong_review_of_access_is_shown_and_made_on_the_revision_it_noted() {
    let w = world();
    w.hub.person("bob", "publisher");
    let rules = json!([{ "principal_kind": "user", "principal": "bob", "role": "viewer" }]);
    let change = json!([{ "kind": "access", "visibility": "all_users", "rules": rules }]);
    let id = w.prepared(change.clone());
    let page = w.page(&id).text();
    assert!(
        page.contains("opened to all_users instead of private"),
        "{page}"
    );
    assert!(
        page.contains("the user bob (id ") && page.contains(") as viewer is given the role"),
        "{page}"
    );

    // Another change of the space comes first: the review makes nothing.
    w.patch(&json!({ "settings": { "capacity": { "max_instances": 2 } } }));
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "report");
    assert_eq!(done.status, 409, "{}", done.text());
    let access = w.hub.api(
        "GET",
        "/api/v1/spaces/report/access",
        Some(&w.alice.token),
        None,
    );
    assert_eq!(access.json()["visibility"], "private");
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");

    // Prepared again, it is made, and only what it showed.
    let id = w.prepared(change);
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "report");
    assert_eq!(done.status, 303, "{}", done.text());
    let access = w.hub.api(
        "GET",
        "/api/v1/spaces/report/access",
        Some(&w.alice.token),
        None,
    );
    assert_eq!(access.json()["visibility"], "all_users");
    assert_eq!(access.json()["rules"], rules);
    assert_eq!(w.space()["settings"]["capacity"]["max_instances"], 2);

    // The same access is no review.
    let reply = w.prepare(json!([{ "kind": "access", "visibility": "all_users", "rules": rules }]));
    assert_eq!(reply.status, 400, "{}", reply.text());
    // Settings and access are two reviews.
    let reply = w.prepare(json!([
        { "kind": "access", "visibility": "public", "rules": [] },
        { "kind": "settings", "settings": { "capacity": { "max_instances": 3 } } }
    ]));
    assert_eq!(reply.status, 400, "{}", reply.text());
    // A rule that names a role this Hub does not know is refused.
    let reply = w.prepare(json!([{ "kind": "access", "visibility": "all_users",
        "rules": [{ "principal_kind": "user", "principal": "bob", "role": "auditor" }] }]));
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.json()["code"], "role.not_found", "{}", reply.text());
}

#[test]
fn an_alias_and_the_primary_address_are_reviewed_in_words_and_made_once() {
    let w = world();
    let id = w.prepared(json!([{ "kind": "address_add", "value": "report-two" }]));
    assert!(
        w.page(&id)
            .text()
            .contains("The alias report-two is added to the space.")
    );
    // Named twice in one review: refused.
    let twice = w.prepare(json!([
        { "kind": "address_add", "value": "report-two" },
        { "kind": "address_remove", "value": "report-two" }
    ]));
    assert_eq!(twice.status, 400, "{}", twice.text());
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "report");
    assert_eq!(done.status, 303, "{}", done.text());
    let list = w.hub.api(
        "GET",
        "/api/v1/spaces/report/addresses",
        Some(&w.alice.token),
        None,
    );
    assert!(list.text().contains("report-two"), "{}", list.text());
    // A second press is refused: a review is used once.
    let again = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "report");
    assert_eq!(again.status, 409, "{}", again.text());
}

#[test]
fn the_deletion_of_a_space_is_a_review_by_itself_and_needs_its_name() {
    let w = world();
    let mixed = w.prepare(json!([
        { "kind": "delete_space" },
        { "kind": "secret_set", "name": "A", "value": "v" }
    ]));
    assert_eq!(mixed.status, 400, "{}", mixed.text());
    let id = w.prepared(json!([{ "kind": "delete_space" }]));
    let page = w.page(&id).text();
    assert!(page.contains("It cannot be brought back."), "{page}");
    let wrong = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "wrong");
    assert_eq!(wrong.status, 400, "{}", wrong.text());
    assert_eq!(w.space()["name"], "report");
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "report");
    assert_eq!(done.status, 303, "{}", done.text());
    let gone = w
        .hub
        .api("GET", "/api/v1/spaces/report", Some(&w.alice.token), None);
    assert_eq!(gone.status, 404, "{}", gone.text());
}

#[test]
fn the_access_to_the_spaces_own_state_is_one_update_with_the_settings() {
    let w = world();
    let id = w.prepared(json!([
        { "kind": "settings", "settings": { "launch": { "command": ["x"] } } },
        { "kind": "self_access", "enabled": true }
    ]));
    let page = w.page(&id).text();
    assert!(page.contains("switched on (it is off now)"), "{page}");
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "report");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(w.space()["settings"]["launch"]["command"], json!(["x"]));
}

#[test]
fn an_account_that_cannot_prove_itself_again_is_told_the_command_when_it_prepares() {
    let hub = PlainHub::start(ON);
    let _ = hub.person("carol", "publisher");
    hub.add_space(
        "lone",
        "carol",
        Visibility::Private,
        None,
        "fastapi",
        T0 + 1,
    );
    // An account with no local password the Hub may check, and no provider:
    // it cannot prove itself again.
    hub.runtime.block_on(async {
        use openseat_store::repo::UserRepo;
        let mut user = hub.app.store.user_by_name("carol").await.unwrap().unwrap();
        user.password_hash = None;
        hub.app.store.update_user(&user).await.unwrap();
    });
    let cookie = unproven_cookie(&hub, "carol");
    let token = token_of(&hub, &cookie);
    let strong = json!({ "space": "lone", "return_to": "/", "changes": strong_launch() });
    let reply = call(&hub, "POST", "/api/v1/reviews", &token, Some(&strong));
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code_of(&reply), "auth.recent_signin_required");
    assert!(reply.text().contains("openseat login"), "{}", reply.text());
    // A review of the first strength is still made, with its button.
    let weak = json!({ "space": "lone", "return_to": "/", "changes": SET_SIZE(2) });
    let reply = call(&hub, "POST", "/api/v1/reviews", &token, Some(&weak));
    assert_eq!(reply.status, 201, "{}", reply.text());
}

#[test]
fn one_timer_empties_the_reviews_that_ran_out_and_no_other() {
    // DB-28 (3). The timer of a review runs `empty_when_over`; here it is
    // run with a short wait, not the five minutes of a review.
    let w = world();
    let id = w.prepared(json!([{ "kind": "secret_set", "name": "K", "value": "sealed-text" }]));
    let now = w.hub.app.now();
    // One that runs out a second from now, one that waits five minutes.
    clone_row(&w, &id, "soon", now - 100_000, now + 1_000);
    assert_ne!(w.row("soon").changes, "[]");
    w.hub
        .runtime
        .block_on(openseat_hub::api::reviews::empty_when_over(
            w.hub.app.clone(),
            std::time::Duration::from_millis(1_500),
        ));
    assert_eq!(w.row("soon").changes, "[]");
    assert_ne!(
        w.row(&id).changes,
        "[]",
        "the waiting review keeps its changes"
    );
    // It can still be agreed to, and its secret is taken.
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 303, "{}", done.text());
}

#[test]
fn a_review_with_no_changes_left_cannot_be_confirmed_and_does_not_say_it_was_done() {
    // DB-28 (3): the page of an emptied review that still waits.
    let w = world();
    let id = w.prepared(SET_SIZE(3));
    let now = w.hub.app.now();
    let mut row = w.row(&id);
    row.id = "hollow".to_owned();
    row.changes = "[]".to_owned();
    row.expires_at = now + 300_000;
    assert!(
        w.hub
            .runtime
            .block_on(w.hub.app.store.insert_review(&row, 50, now))
            .unwrap()
    );
    let done = agree(&w.hub, &w.alice.cookie, "hollow");
    assert_ne!(done.status, 303, "{}", done.text());
    assert_eq!(done.status, 410, "{}", done.text());
    assert_eq!(w.review("hollow").json()["state"], "failed");
    assert_eq!(w.review("hollow").json()["error"], "review.expired");
    assert_eq!(
        w.space()["settings"]["capacity"]["max_instances"],
        Value::Null
    );
}

#[test]
fn a_secret_is_begun_not_made_when_the_review_ends_and_the_page_says_so() {
    // DB-28 (4): the deployer took the secret and makes it as it replaces
    // the instances; the review is not "done".
    let w = world();
    let id = w.prepared(json!([{ "kind": "secret_set", "name": "K", "value": "v" }]));
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 303, "{}", done.text());
    let review = w.review(&id).json();
    assert_eq!(review["state"], "begun");
    assert_eq!(review["error"], Value::Null);
    // The change to follow, which is one of the space.
    let change = review["change_ids"][0].as_str().expect("a change");
    assert_eq!(review["change_ids"].as_array().unwrap().len(), 1);
    let page = w.page(&id).text();
    assert!(page.contains(change), "{page}");
    let store = &w.hub.app.store;
    let known = w
        .hub
        .runtime
        .block_on(openseat_store::repo::DeploymentRepo::change(
            store,
            change.parse().unwrap(),
        ));
    let known = known.unwrap().expect("the change");
    assert_eq!(format!("{:?}", known.kind), "Secrets");
    assert!(page.contains("is making them"), "{page}");
    assert!(!page.contains("its changes were made"), "{page}");
}

#[test]
fn reviews_left_running_are_emptied_when_a_hub_starts() {
    // DB-28: the sealed value of a review that was used and never ended.
    let w = world();
    let id = w.prepared(json!([{ "kind": "secret_set", "name": "K", "value": "sealed-text" }]));
    let session = w.row(&id).session_id;
    let used = w
        .hub
        .runtime
        .block_on(w.hub.app.store.use_review(&id, session, w.hub.app.now()))
        .unwrap();
    assert!(used.is_some());
    assert_ne!(w.row(&id).changes, "[]");
    let emptied = w
        .hub
        .runtime
        .block_on(openseat_store::repo::ReviewRepo::empty_running_reviews(
            &w.hub.app.store,
        ))
        .unwrap();
    assert_eq!(emptied, 1);
    assert_eq!(w.row(&id).changes, "[]");
    assert_eq!(w.review(&id).json()["state"], "running");
}

// ---- order 041: DB-30 ----------------------------------------------------

#[test]
fn adding_or_replacing_a_secret_is_strong_and_removing_one_is_not() {
    let w = world();
    let id = w.prepared(json!([{ "kind": "secret_set", "name": "TOKEN", "value": "v1" }]));
    assert_eq!(w.review(&id).json()["strength"], "strong");
    let page = w.page(&id).text();
    assert!(page.contains("name=\"password\""), "{page}");
    assert!(page.contains("environment variable"), "{page}");
    // The button alone does nothing, and nothing is stored.
    assert_eq!(agree_bare(&w.hub, &w.alice.cookie, &id).status, 400);
    assert!(w.secrets().is_empty());
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    let mut tries = 0;
    while w.secrets().is_empty() && tries < 50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        tries += 1;
    }
    assert_eq!(w.secrets(), ["TOKEN"]);
    // Replacing one is as strong.
    let id = w.prepared(json!([{ "kind": "secret_set", "name": "TOKEN", "value": "v2" }]));
    assert_eq!(w.review(&id).json()["strength"], "strong");
    // Removing one is of the first strength: one button.
    let id = w.prepared(json!([{ "kind": "secret_delete", "name": "TOKEN" }]));
    assert_eq!(w.review(&id).json()["strength"], "confirm");
    assert_eq!(agree_bare(&w.hub, &w.alice.cookie, &id).status, 303);
}

/// The state of the space's approval, as a refused prepare tells it.
fn current_state(w: &World) -> String {
    let reply = w.prepare(json!([{ "kind": "owner_approve", "state": "x" }]));
    assert_eq!(reply.status, 409, "{}", reply.text());
    let text = reply.json()["message"].as_str().unwrap().to_owned();
    let (_, rest) = text.split_once("it is ").expect("the state is told");
    rest.split(',').next().unwrap().to_owned()
}

#[test]
fn the_owners_approval_is_worked_out_when_prepared_shown_in_words_and_refused_when_it_moved() {
    let w = world();
    // A state that is not the current one is refused at prepare.
    let state = current_state(&w);
    assert_eq!(state.len(), 64, "{state}");
    // A collaborator changes the settings; the owner has approved nothing.
    let bob = w.hub.person("bob", "publisher");
    let space_id = w.hub.runtime.block_on(async {
        use openseat_store::repo::SpaceRepo;
        w.hub
            .app
            .store
            .space_by_name("report")
            .await
            .unwrap()
            .unwrap()
            .id
    });
    w.hub.grant_user(
        space_id,
        "bob",
        openseat_store::model::SpaceRole::Collaborator,
    );
    let revision = w.space()["revision"].as_i64().unwrap().to_string();
    let changed = common::http(
        w.hub.port,
        "PATCH",
        &w.hub.host(),
        "/api/v1/spaces/report",
        &[
            ("Authorization", &format!("Bearer {}", bob.token)),
            ("Content-Type", "application/json"),
            ("If-Match", &revision),
        ],
        Some(
            json!({ "settings": { "capacity": { "max_instances": 2 } } })
                .to_string()
                .as_bytes(),
        ),
    );
    assert_eq!(changed.status, 200, "{}", changed.text());
    w.hub.runtime.block_on(w.hub.app.events.flush());
    let state = current_state(&w);
    let id = w.prepared(json!([{ "kind": "owner_approve", "state": state }]));
    assert_eq!(w.review(&id).json()["strength"], "strong");
    let page = w.page(&id).text();
    assert!(page.contains("approves the whole state"), "{page}");
    assert!(
        page.contains("Changed since the owner last approved"),
        "{page}"
    );
    assert!(page.contains("the active version"), "{page}");
    assert!(
        page.contains("the settings: capacity.max_instances"),
        "{page}"
    );
    assert!(page.contains("last changed by bob"), "{page}");
    assert!(page.contains("the secrets"), "{page}");
    // The opaque digest is not the words.
    assert!(page.contains(&state), "{page}");
    // The space's state moves (a secret is set by the owner's own route)
    // before the agreement: the review makes nothing.
    let set = w.hub.api(
        "PUT",
        "/api/v1/spaces/report/secrets/LATE",
        Some(&w.alice.token),
        Some(r#"{"value":"v"}"#),
    );
    assert!(set.status < 300, "{}", set.text());
    let mut tries = 0;
    while !w.secrets().contains(&"LATE".to_owned()) && tries < 50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        tries += 1;
    }
    let refused = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert!(
        refused
            .text()
            .contains("changed after this review was prepared"),
        "{}",
        refused.text()
    );
    assert_eq!(w.review(&id).json()["state"], "failed");
}

#[test]
fn an_access_rule_is_noted_by_id_and_a_name_that_changed_hands_refuses_the_review() {
    use openseat_store::repo::UserRepo;
    let w = world();
    w.hub.person("bob", "publisher");
    let bob_id = |w: &World| {
        w.hub
            .runtime
            .block_on(async { w.hub.app.store.user_by_name("bob").await.unwrap().unwrap() })
    };
    let first = bob_id(&w);
    let rules = json!([{ "principal_kind": "user", "principal": "bob", "role": "viewer" }]);
    let id = w.prepared(json!([{ "kind": "access", "visibility": "all_users", "rules": rules }]));
    let page = w.page(&id).text();
    assert!(page.contains(&format!("(id {})", first.id)), "{page}");
    // `bob` is deleted and another person is given the name.
    w.hub.runtime.block_on(async {
        w.hub
            .app
            .store
            .delete_user(first.id, first.revision)
            .await
            .unwrap();
    });
    w.hub.person("bob", "publisher");
    assert_ne!(bob_id(&w).id, first.id);
    let refused = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert!(
        refused
            .text()
            .contains("changed after this review was prepared"),
        "{}",
        refused.text()
    );
    assert!(w.space()["visibility"] != "all_users");
}

#[test]
fn an_integration_is_noted_by_id_and_shown_by_name_kind_and_id() {
    use openseat_store::repo::IntegrationRepo;
    let w = world();
    let made = openseat_store::conformance::integrations::integration("gh");
    w.hub
        .runtime
        .block_on(w.hub.app.store.insert_integration(&made))
        .unwrap();
    let change = json!([{ "kind": "integration_attach", "integration": "gh", "as": "viewer" }]);
    let id = w.prepared(change);
    let page = w.page(&id).text();
    assert!(page.contains("gh (kind: user; id:"), "{page}");
    assert!(page.contains(&made.id.to_string()), "{page}");
    // The name is given to another integration before the agreement.
    let other = openseat_store::conformance::integrations::integration("gh");
    w.hub.runtime.block_on(async {
        w.hub.app.store.delete_integration(made.id).await.unwrap();
        w.hub.app.store.insert_integration(&other).await.unwrap();
    });
    let refused = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert!(
        refused
            .text()
            .contains("changed after this review was prepared"),
        "{}",
        refused.text()
    );
}

#[test]
fn a_proof_by_password_is_recorded_as_an_event_and_the_name_is_compared_as_typed() {
    let w = world();
    let id = w.prepared(strong_launch());
    // The name as typed: a space after it is not the name.
    let padded = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "report%20");
    assert_eq!(padded.status, 400, "{}", padded.text());
    let kinds = || {
        w.hub.runtime.block_on(async {
            use openseat_store::repo::EventRepo;
            w.hub.app.events.flush().await;
            w.hub
                .app
                .store
                .list_events(None, None, 1000)
                .await
                .unwrap()
                .into_iter()
                .map(|e| e.kind)
                .collect::<Vec<_>>()
        })
    };
    assert!(!kinds().contains(&"review.proved".to_owned()));
    assert_eq!(
        agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "report").status,
        303
    );
    assert!(
        kinds().contains(&"review.proved".to_owned()),
        "{:?}",
        kinds()
    );
}

// ---- the schedule of a job (dashboard piece D3c1) --------------------------

/// A job space of alice's, `nightly`, with a type but no deployment.
fn add_job(w: &World) {
    add_job_with(w, "nightly", None);
}

/// A job space of alice's with the given name and a stored schedule that
/// need not be valid.
fn add_job_with(w: &World, name: &str, schedule: Option<&str>) {
    use openseat_store::model::{Owner, Space, SpaceKind};
    use openseat_store::repo::{SpaceRepo, UserRepo};
    use openseat_types::id::{SpaceId, SpaceName};
    use openseat_types::settings::SpaceSettings;
    w.hub.runtime.block_on(async {
        let owner = w
            .hub
            .app
            .store
            .user_by_name("alice")
            .await
            .unwrap()
            .unwrap();
        let space = Space {
            id: SpaceId::new(),
            created_at: T0,
            updated_at: T0 + 1,
            revision: 1,
            name: name.parse::<SpaceName>().unwrap(),
            content_type: "script".to_owned(),
            kind: SpaceKind::Job,
            title: None,
            external: None,
            owner: Owner::User(owner.id),
            visibility: Visibility::Private,
            settings: {
                let mut settings = SpaceSettings::default();
                settings.job.schedule = schedule.map(str::to_owned);
                settings
            },
            active_version_id: None,
            secrets_revision: 0,
            node_id: "node-1".to_owned(),
            backend: None,
        };
        w.hub.app.store.insert_space(&space).await.unwrap();
    });
}

impl World {
    fn prepare_for(&self, space: &str, changes: Value) -> Reply {
        let body = json!({ "space": space, "changes": changes, "return_to": "/" });
        call(
            &self.hub,
            "POST",
            "/api/v1/reviews",
            &self.token,
            Some(&body),
        )
    }

    fn schedule_of(&self, space: &str) -> Reply {
        self.hub.api(
            "GET",
            &format!("/api/v1/spaces/{space}/schedule"),
            Some(&self.alice.token),
            None,
        )
    }
}

const SET_SCHEDULE: fn(&str) -> Value = |fields| json!([{ "kind": "schedule_set", "schedule": fields, "timezone": "Europe/Warsaw", "missed": "run_once" }]);

#[test]
fn a_schedule_is_set_and_cleared_by_a_review_of_the_first_strength_in_words() {
    let w = world();
    add_job(&w);
    // The token itself may not set or clear it.
    for (method, body) in [
        ("PUT", Some(json!({ "schedule": "0 7 * * *" }))),
        ("DELETE", None),
    ] {
        let reply = call(
            &w.hub,
            method,
            "/api/v1/spaces/nightly/schedule",
            &w.token,
            body.as_ref(),
        );
        assert_eq!(reply.status, 403, "{method}: {}", reply.text());
        assert_eq!(code_of(&reply), "auth.review_required");
    }
    assert_eq!(w.schedule_of("nightly").status, 404);

    // Set: one button, the words say what it will be.
    let reply = w.prepare_for("nightly", SET_SCHEDULE("0  7 * * *"));
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "confirm");
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let page = w.page(&id).text();
    assert!(
        page.contains(
            "The space is given the schedule `0 7 * * *` in the time zone Europe/Warsaw, \
             missed firings made up once."
        ),
        "{page}"
    );
    assert!(!page.contains("name=\"confirm\""), "{page}");
    // Nothing is set by reading it.
    assert_eq!(w.schedule_of("nightly").status, 404);
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(w.review(&id).json()["state"], "done");
    let shown = w.schedule_of("nightly");
    assert_eq!(shown.status, 200, "{}", shown.text());
    assert_eq!(shown.json()["schedule"], "0 7 * * *");
    assert_eq!(shown.json()["timezone"], "Europe/Warsaw");
    assert_eq!(shown.json()["missed"], "run_once");

    // The same schedule again is no change; a different one is shown as old
    // and new.
    let same = w.prepare_for("nightly", SET_SCHEDULE("0 7 * * *"));
    assert_eq!(same.status, 400, "{}", same.text());
    let id = w.prepared_for("nightly", SET_SCHEDULE("30 6 * * 1"));
    let page = w.page(&id).text();
    assert!(
        page.contains("The schedule changes from `0 7 * * *` in the time zone Europe/Warsaw"),
        "{page}"
    );
    assert!(
        page.contains("to `30 6 * * 1` in the time zone Europe/Warsaw"),
        "{page}"
    );

    // The token may pause and resume it directly, with no review.
    for what in ["pause", "resume"] {
        let reply = call(
            &w.hub,
            "POST",
            &format!("/api/v1/spaces/nightly/schedule/{what}"),
            &w.token,
            None,
        );
        assert_eq!(reply.status, 200, "{what}: {}", reply.text());
    }

    // Clear: the words name what goes.
    let id = w.prepared_for("nightly", json!([{ "kind": "schedule_clear" }]));
    let page = w.page(&id).text();
    assert!(
        page.contains("The schedule `0 7 * * *` in the time zone Europe/Warsaw, missed firings made up once is cleared"),
        "{page}"
    );
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    assert_eq!(w.schedule_of("nightly").status, 404);
    // With none, a clear is refused when it is prepared, as the route would.
    let reply = w.prepare_for("nightly", json!([{ "kind": "schedule_clear" }]));
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert_eq!(code_of(&reply), "schedule.not_set");
}

impl World {
    fn prepared_for(&self, space: &str, changes: Value) -> String {
        let reply = self.prepare_for(space, changes);
        assert_eq!(reply.status, 201, "{}", reply.text());
        reply.json()["id"].as_str().unwrap().to_owned()
    }
}

#[test]
fn a_schedule_the_route_would_refuse_is_refused_when_the_review_is_prepared() {
    let w = world();
    add_job(&w);
    // A service has no schedule.
    let reply = w.prepare_for("report", SET_SCHEDULE("0 7 * * *"));
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code_of(&reply), "schedule.not_job");
    // Nonsense, a zone that is none, and a schedule that fires too often.
    let reply = w.prepare_for("nightly", SET_SCHEDULE("every day"));
    assert_eq!(code_of(&reply), "schedule.invalid", "{}", reply.text());
    let reply = w.prepare_for(
        "nightly",
        json!([{ "kind": "schedule_set", "schedule": "0 7 * * *", "timezone": "Mars/Base" }]),
    );
    assert_eq!(code_of(&reply), "schedule.invalid", "{}", reply.text());
    let reply = w.prepare_for(
        "nightly",
        json!([{ "kind": "schedule_set", "schedule": "* * * * *" }]),
    );
    assert_eq!(code_of(&reply), "schedule.too_frequent", "{}", reply.text());
    // One schedule change to a review, and with no other change that moves
    // the space's revision.
    for changes in [
        json!([
            { "kind": "schedule_set", "schedule": "0 7 * * *" },
            { "kind": "schedule_clear" }
        ]),
        json!([
            { "kind": "schedule_set", "schedule": "0 7 * * *" },
            { "kind": "settings", "settings": { "capacity": { "max_instances": 2 } } }
        ]),
        json!([
            { "kind": "schedule_set", "schedule": "0 7 * * *" },
            { "kind": "address_add", "value": "nightly-alias" }
        ]),
    ] {
        let reply = w.prepare_for("nightly", changes.clone());
        assert_eq!(reply.status, 400, "{changes}: {}", reply.text());
    }
    // With a secret it is one review, and that is strong.
    let reply = w.prepare_for(
        "nightly",
        json!([
            { "kind": "schedule_set", "schedule": "0 7 * * *" },
            { "kind": "secret_set", "name": "KEY", "value": "v" }
        ]),
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "strong");
    // A schedule is a key of the settings no longer reached that way.
    let reply = w.prepare_for(
        "nightly",
        json!([{ "kind": "settings", "settings": { "job": { "schedule": "0 7 * * *" } } }]),
    );
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(w.schedule_of("nightly").status == 404);
}

#[test]
fn a_space_that_changed_since_refuses_a_schedule_review_and_nothing_is_set() {
    let w = world();
    add_job(&w);
    let id = w.prepared_for("nightly", SET_SCHEDULE("0 7 * * *"));
    // Someone changes the space meanwhile.
    let revision = w
        .hub
        .api("GET", "/api/v1/spaces/nightly", Some(&w.alice.token), None)
        .json()["revision"]
        .as_i64()
        .unwrap()
        .to_string();
    let reply = common::http(
        w.hub.port,
        "PATCH",
        &w.hub.host(),
        "/api/v1/spaces/nightly",
        &[
            ("Authorization", &format!("Bearer {}", w.alice.token)),
            ("Content-Type", "application/json"),
            ("If-Match", &revision),
        ],
        Some(json!({ "title": "A new title" }).to_string().as_bytes()),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert!(
        done.text().contains("changed after this review"),
        "{}",
        done.text()
    );
    assert_eq!(w.schedule_of("nightly").status, 404);
    let review = w.review(&id).json();
    assert_eq!(review["state"], "failed");
    assert_eq!(review["error"], "review.object_changed");
}

// ---- the Git source and the mail of a space (dashboard piece D3c2) ---------

const MAIL_ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.test\"\n\
    [email]\nhost = \"127.0.0.1\"\nport = 9\nencryption = \"none\"\n\
    from = \"Open Seat Hub <hub@example.com>\"\nallowed_domains = [\"example.com\"]\n";

/// Like `world`, with the dashboard and the mail on, and the job `nightly`.
fn world_with_mail() -> World {
    world_with_extra(MAIL_ON)
}

/// Like `world_of`, with the job `nightly`.
fn world_with_extra(config: &str) -> World {
    let w = world_of(config);
    add_job(&w);
    w
}

impl World {
    fn api_of(&self, method: &str, path: &str, body: Option<&Value>) -> Reply {
        self.hub.api(
            method,
            path,
            Some(&self.alice.token),
            body.map(Value::to_string).as_deref(),
        )
    }

    /// An integration `gh` that can be a source, and alice's working
    /// connection to it.
    fn add_integration(&self) {
        use openseat_store::conformance::integrations::{connection, integration};
        use openseat_store::repo::{IntegrationRepo, UserRepo};
        self.hub.runtime.block_on(async {
            let store = &self.hub.app.store;
            let made = integration("gh");
            store.insert_integration(&made).await.unwrap();
            let user = store.user_by_name("alice").await.unwrap().unwrap();
            store
                .put_connection(&connection(&user, &made))
                .await
                .unwrap();
        });
    }
}

const SET_SOURCE: fn(bool) -> Value = |follow| {
    json!([{ "kind": "source_set", "integration": "gh", "repository": "acme/site",
             "ref": "main", "path": "docs", "follow": follow }])
};

#[test]
fn a_source_is_set_by_a_strong_review_and_ended_by_reviews_of_the_first_strength() {
    let w = world_with_mail();
    w.add_integration();
    // The token itself may do none of it.
    for (method, path, body) in [
        (
            "PUT",
            "/api/v1/spaces/nightly/source",
            Some(json!({ "integration": "gh", "repository": "acme/site", "ref": "main" })),
        ),
        ("DELETE", "/api/v1/spaces/nightly/source/follow", None),
        ("DELETE", "/api/v1/spaces/nightly/source", None),
    ] {
        let reply = call(&w.hub, method, path, &w.token, body.as_ref());
        assert_eq!(reply.status, 403, "{method} {path}: {}", reply.text());
        assert_eq!(code_of(&reply), "auth.review_required");
    }
    // Setting: strong, in words, with the password and the space's name.
    let reply = w.prepare_for("nightly", SET_SOURCE(true));
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "strong");
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let page = w.page(&id).text();
    assert!(
        page.contains(
            "The space is given the Git source the repository acme/site at main, directory docs, \
             through the integration gh (kind: user; id: "
        ),
        "{page}"
    );
    assert!(page.contains("The space follows it"), "{page}");
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/source", None)
            .status,
        409
    );
    // The button alone, or the wrong name, makes nothing.
    assert_ne!(agree_bare(&w.hub, &w.alice.cookie, &id).status, 303);
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/source", None)
            .status,
        409
    );
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "nightly");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(w.review(&id).json()["state"], "done");
    let shown = w
        .api_of("GET", "/api/v1/spaces/nightly/source", None)
        .json();
    assert_eq!(shown["repository"], "acme/site");
    assert_eq!(shown["path"], "docs");
    assert_eq!(shown["follow"], true);
    // The same source again is no change; a different ref is old and new.
    assert_eq!(w.prepare_for("nightly", SET_SOURCE(true)).status, 400);
    // A source the route would refuse is refused when prepared.
    for (change, code) in [
        (
            json!([{ "kind": "source_set", "integration": "nope", "repository": "a/b", "ref": "m" }]),
            "integration.not_found",
        ),
        (
            json!([{ "kind": "source_set", "integration": "gh", "repository": "not a repo", "ref": "m" }]),
            "source.invalid",
        ),
        (
            json!([{ "kind": "source_set", "integration": "gh", "repository": "a/b", "ref": "m", "path": "/etc" }]),
            "source.invalid",
        ),
    ] {
        let reply = w.prepare_for("nightly", change.clone());
        assert_eq!(code_of(&reply), code, "{change}: {}", reply.text());
    }
    // The cache of Rust builds: once in a review, and nothing but it is done.
    let twice = json!([{ "kind": "cache_clear" }, { "kind": "cache_clear" }]);
    assert_eq!(w.prepare_for("nightly", twice).status, 400);
    let reply = w.prepare_for("nightly", json!([{ "kind": "cache_clear" }]));
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "confirm");
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let page = w.page(&id).text();
    for says in [
        "compiles everything again",
        "may still go live",
        "Rolling back",
    ] {
        assert!(page.contains(says), "{says}: {page}");
    }
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    let route = "/api/v1/spaces/nightly/cache/clear";
    let next = w.api_of("POST", route, None).json();
    assert_eq!(next["generation"], 2, "the review raised it once: {next}");
    // Two source changes in one review are refused.
    let reply = w.prepare_for(
        "nightly",
        json!([{ "kind": "source_unfollow" }, { "kind": "source_clear" }]),
    );
    assert_eq!(reply.status, 400, "{}", reply.text());
    // Unfollowing: the first strength.
    let reply = w.prepare_for("nightly", json!([{ "kind": "source_unfollow" }]));
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "confirm");
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    assert!(
        w.page(&id)
            .text()
            .contains("The space stops following its Git source"),
    );
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    let shown = w
        .api_of("GET", "/api/v1/spaces/nightly/source", None)
        .json();
    assert_eq!(shown["follow"], false);
    // Nothing is followed now, so there is nothing to turn off.
    assert_eq!(
        w.prepare_for("nightly", json!([{ "kind": "source_unfollow" }]))
            .status,
        400
    );
    // Clearing: a review that went stale refuses and removes nothing.
    let id = w.prepared_for("nightly", json!([{ "kind": "source_clear" }]));
    // Someone changes the source meanwhile (through the store: the route
    // needs a sign-in in person).
    w.hub.runtime.block_on(async {
        use openseat_store::repo::{IntegrationRepo, SpaceRepo};
        let space = w
            .hub
            .app
            .store
            .space_by_name("nightly")
            .await
            .unwrap()
            .unwrap();
        let mut source = w.hub.app.store.source(space.id).await.unwrap().unwrap();
        source.repository = "acme/other".to_owned();
        w.hub.app.store.put_source(&source).await.unwrap();
    });
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/source", None)
            .status,
        200
    );
    let id = w.prepared_for("nightly", json!([{ "kind": "source_clear" }]));
    assert!(w.page(&id).text().contains("acme/other"));
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/source", None)
            .status,
        409
    );
    assert_eq!(
        code_of(&w.prepare_for("nightly", json!([{ "kind": "source_clear" }]))),
        "source.not_set"
    );
}

#[test]
fn the_mail_settings_are_set_by_a_review_of_the_first_strength_in_words() {
    let w = world_with_mail();
    let mail = |changes: Value| w.prepare_for("nightly", changes);
    // The token itself may not.
    let reply = call(
        &w.hub,
        "PUT",
        "/api/v1/spaces/nightly/mail",
        &w.token,
        Some(&json!({ "on_failure": ["owner"] })),
    );
    assert_eq!(code_of(&reply), "auth.review_required");
    let reply = mail(
        json!([{ "kind": "mail_set", "on_success": ["viewers"], "on_failure": ["owner", "ops@example.com"] }]),
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "confirm");
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let page = w.page(&id).text();
    assert!(
        page.contains("A run that succeeds is mailed to viewers (to nobody now).")
            && page.contains("mailed to owner, ops@example.com (to nobody now)"),
        "{page}"
    );
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/mail", None).json()["revision"],
        0
    );
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    let shown = w.api_of("GET", "/api/v1/spaces/nightly/mail", None).json();
    assert_eq!(shown["on_success"], json!(["viewers"]));
    assert_eq!(shown["on_failure"], json!(["owner", "ops@example.com"]));
    // As old and new; the same lists are no change; what the route refuses
    // is refused when prepared.
    let id = w.prepared_for(
        "nightly",
        json!([{ "kind": "mail_set", "on_failure": ["owner"] }]),
    );
    let page = w.page(&id).text();
    assert!(
        page.contains("mailed to nobody (to viewers now)")
            && page.contains("(to owner, ops@example.com now)"),
        "{page}"
    );
    assert_eq!(
        mail(json!([{ "kind": "mail_set", "on_success": ["viewers"], "on_failure": ["owner", "ops@example.com"] }]))
            .status,
        400
    );
    let reply = mail(json!([{ "kind": "mail_set", "on_failure": ["x@elsewhere.test"] }]));
    assert_eq!(
        code_of(&reply),
        "mail.recipient_not_allowed",
        "{}",
        reply.text()
    );
    let reply = w.prepare_for(
        "report",
        json!([{ "kind": "mail_set", "on_failure": ["owner"] }]),
    );
    assert_eq!(code_of(&reply), "mail.not_job", "{}", reply.text());
    // Someone changes the mail meanwhile: the review makes nothing.
    let set = w.api_of(
        "PUT",
        "/api/v1/spaces/nightly/mail",
        Some(&json!({ "on_failure": ["viewers"] })),
    );
    assert_eq!(set.status, 400, "no If-Match: {}", set.text());
    w.hub.runtime.block_on(async {
        use openseat_store::repo::SpaceRepo;
        let space = w
            .hub
            .app
            .store
            .space_by_name("nightly")
            .await
            .unwrap()
            .unwrap();
        w.hub
            .app
            .deployer
            .set_mail_settings(
                space.id,
                space.owner.user().unwrap(),
                1,
                &openseat_types::api::mail::SetMailSettings {
                    on_success: Vec::new(),
                    on_failure: vec!["viewers".to_owned()],
                },
            )
            .await
            .unwrap();
    });
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/mail", None).json()["on_failure"],
        json!(["viewers"])
    );
}

#[test]
fn a_schedule_that_no_longer_parses_is_cleared_by_a_review_showing_what_is_stored() {
    let w = world();
    add_job_with(&w, "broken", Some("not a schedule"));
    let id = w.prepared_for("broken", json!([{ "kind": "schedule_clear" }]));
    let page = w.page(&id).text();
    assert!(page.contains("`not a schedule`"), "{page}");
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    assert_eq!(w.review(&id).json()["state"], "done");
    assert_eq!(w.schedule_of("broken").status, 404);
}

#[test]
fn a_schedule_and_a_secret_in_one_review_are_made_in_order_and_the_review_is_strong() {
    let w = world();
    add_job(&w);
    let changes = json!([
        { "kind": "secret_set", "name": "TOKEN", "value": "v" },
        { "kind": "schedule_set", "schedule": "0 7 * * *", "timezone": "Europe/Warsaw" }
    ]);
    let reply = w.prepare_for("nightly", changes);
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "strong");
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    // The schedule comes before the secret on the page, whatever the order
    // it was asked in.
    let page = w.page(&id).text();
    let at_schedule = page.find("is given the schedule").expect(&page);
    let at_secret = page.find("The secret TOKEN").expect(&page);
    assert!(at_schedule < at_secret, "{page}");
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "nightly");
    assert_eq!(done.status, 303, "{}", done.text());
    let shown = w.schedule_of("nightly");
    assert_eq!(shown.status, 200, "{}", shown.text());
    assert_eq!(shown.json()["schedule"], "0 7 * * *");
}

/// `nightly`'s approval state, for an integration attached as the owner's.
fn state_of_nightly(w: &World) -> String {
    let reply = w.prepare_for(
        "nightly",
        json!([{ "kind": "owner_approve", "state": "x" }]),
    );
    assert_eq!(reply.status, 409, "{}", reply.text());
    let text = reply.json()["message"].as_str().unwrap().to_owned();
    let (_, rest) = text.split_once("it is ").expect("the state is told");
    rest.split(',').next().unwrap().to_owned()
}

/// Sets `nightly`'s source by a strong review.
fn set_source_by_review(w: &World, follow: bool, git_ref: &str) {
    let change = json!([{ "kind": "source_set", "integration": "gh", "repository": "acme/site",
                          "ref": git_ref, "follow": follow }]);
    let id = w.prepared_for("nightly", change);
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "nightly");
    assert_eq!(done.status, 303, "{}", done.text());
}

/// Changes the stored source of `nightly`, as another person would.
fn change_source(w: &World, change: impl FnOnce(&mut openseat_store::model::Source)) {
    use openseat_store::repo::{IntegrationRepo, SpaceRepo};
    w.hub.runtime.block_on(async {
        let space = w
            .hub
            .app
            .store
            .space_by_name("nightly")
            .await
            .unwrap()
            .unwrap();
        let mut source = w.hub.app.store.source(space.id).await.unwrap().unwrap();
        change(&mut source);
        w.hub.app.store.put_source(&source).await.unwrap();
    });
}

#[test]
fn a_source_beside_an_integration_attached_as_the_owners_is_refused_when_prepared() {
    let w = world_with_mail();
    w.add_integration();
    let state = state_of_nightly(&w);
    let attach =
        json!({ "kind": "integration_attach", "integration": "gh", "as": "owner", "state": state });
    // Following and an owner's attachment cannot be: refused at once.
    let reply = w.prepare_for(
        "nightly",
        json!([attach, { "kind": "source_set", "integration": "gh", "repository": "a/b",
                         "ref": "main", "follow": true }]),
    );
    assert_eq!(
        code_of(&reply),
        "source.follow_owner_integration",
        "{}",
        reply.text()
    );
    // A source that is followed now: the attachment would be refused first.
    set_source_by_review(&w, true, "main");
    for other in [
        json!({ "kind": "source_unfollow" }),
        json!({ "kind": "source_clear" }),
        json!({ "kind": "source_set", "integration": "gh", "repository": "a/b", "ref": "dev" }),
    ] {
        let reply = w.prepare_for("nightly", json!([attach.clone(), other.clone()]));
        assert_eq!(
            code_of(&reply),
            "source.follow_owner_integration",
            "{other}: {}",
            reply.text()
        );
    }
    // A source that is not followed goes beside it: one review.
    change_source(&w, |s| s.follow = false);
    let reply = w.prepare_for(
        "nightly",
        json!([attach, { "kind": "source_set", "integration": "gh", "repository": "a/b", "ref": "dev" }]),
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
}

#[test]
fn a_source_the_route_would_refuse_for_following_is_refused_when_prepared() {
    use openseat_store::repo::{IntegrationRepo, SpaceRepo, UserRepo};
    // Following off in the configuration.
    let w = world_with_extra(&format!("{MAIL_ON}[sources]\nfollow = false\n"));
    w.add_integration();
    let reply = w.prepare_for("nightly", SET_SOURCE(true));
    assert_eq!(
        code_of(&reply),
        "source.follow_disabled",
        "{}",
        reply.text()
    );
    assert_eq!(w.prepare_for("nightly", SET_SOURCE(false)).status, 201);
    // An integration of the owner's is attached.
    let w = world_with_mail();
    w.add_integration();
    w.hub.runtime.block_on(async {
        use openseat_types::api::hub_socket::AttachedAs;
        let store = &w.hub.app.store;
        let space = store.space_by_name("nightly").await.unwrap().unwrap();
        let gh = store.integration_by_name("gh").await.unwrap().unwrap();
        let user = store.user_by_name("alice").await.unwrap().unwrap();
        store
            .put_attachment(
                &openseat_store::model::Attachment {
                    space_id: space.id,
                    integration_id: gh.id,
                    attached_as: AttachedAs::Owner,
                    attached_by: user.id,
                    attached_at: T0,
                },
                space.owner,
            )
            .await
            .unwrap();
    });
    let reply = w.prepare_for("nightly", SET_SOURCE(true));
    assert_eq!(
        code_of(&reply),
        "source.follow_owner_integration",
        "{}",
        reply.text()
    );
    assert_eq!(w.prepare_for("nightly", SET_SOURCE(false)).status, 201);
    // No working connection to the integration.
    let w = world_with_mail();
    w.hub.runtime.block_on(async {
        let other = openseat_store::conformance::integrations::integration("gh");
        w.hub.app.store.insert_integration(&other).await.unwrap();
    });
    let reply = w.prepare_for("nightly", SET_SOURCE(false));
    assert_eq!(
        code_of(&reply),
        "source.connection_missing",
        "{}",
        reply.text()
    );
}

#[test]
fn a_collaborator_cannot_prepare_the_mail_of_a_space_and_the_owner_can() {
    use openseat_store::model::SpaceRole;
    let w = world_with_mail();
    let bob = w.hub.person("bob", "publisher");
    let id = w.hub.runtime.block_on(async {
        use openseat_store::repo::SpaceRepo;
        w.hub
            .app
            .store
            .space_by_name("nightly")
            .await
            .unwrap()
            .unwrap()
            .id
    });
    w.hub.grant_user(id, "bob", SpaceRole::Collaborator);
    let theirs = token_of(&w.hub, &bob.cookie);
    let body = json!({ "space": "nightly", "return_to": "/",
                       "changes": [{ "kind": "mail_set", "on_failure": ["owner"] }] });
    let reply = call(&w.hub, "POST", "/api/v1/reviews", &theirs, Some(&body));
    assert_eq!(reply.status, 403, "{}", reply.text());
    // The same collaborator may prepare what a collaborator may: a source change.
    assert_eq!(
        w.prepare_for(
            "nightly",
            json!([{ "kind": "mail_set", "on_failure": ["owner"] }])
        )
        .status,
        201
    );
}

#[test]
fn an_integration_that_stands_for_another_since_refuses_a_source_review() {
    let w = world_with_mail();
    w.add_integration();
    let id = w.prepared_for("nightly", SET_SOURCE(false));
    w.hub.runtime.block_on(async {
        use openseat_store::repo::IntegrationRepo;
        let store = &w.hub.app.store;
        let was = store.integration_by_name("gh").await.unwrap().unwrap();
        store.delete_integration(was.id).await.unwrap();
        let other = openseat_store::conformance::integrations::integration("gh");
        store.insert_integration(&other).await.unwrap();
    });
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "nightly");
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/source", None)
            .status,
        409
    );
}

#[test]
fn a_source_that_changed_since_refuses_a_set_and_an_unfollow() {
    let w = world_with_mail();
    w.add_integration();
    set_source_by_review(&w, true, "main");
    // A set, prepared against `main`, is refused when the source moved.
    let id = w.prepared_for(
        "nightly",
        json!([{ "kind": "source_set", "integration": "gh", "repository": "acme/site", "ref": "dev" }]),
    );
    change_source(&w, |s| s.git_ref = "other".to_owned());
    let done = agree_strong(&w.hub, &w.alice.cookie, &id, PASSWORD, "nightly");
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/source", None)
            .json()["ref"],
        "other"
    );
    // An unfollow, prepared while followed, is refused when it is not.
    let id = w.prepared_for("nightly", json!([{ "kind": "source_unfollow" }]));
    change_source(&w, |s| s.follow = false);
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
}

// ---- the notification of a space (webhooks, W5a) -----------------------------

const NOTIFY_ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.test\"\n\
    [notifications]\nenabled = true\nallow_private_hosts = [\"127.0.0.1\"]\n";

/// A made-up address whose path stands for the part of an address that is a
/// secret: no page may show it.
const NOTIFY_URL: &str = "https://127.0.0.1:9/hooks/pathsecret0123456789";

impl World {
    /// Alice sets the notification of `nightly` with her own token, as the
    /// command line does (`PUT` with the revision just read).
    fn set_notify(&self, on: &str) -> Value {
        self.set_notify_of("nightly", on)
    }

    fn set_notify_of(&self, space: &str, on: &str) -> Value {
        let path = format!("/api/v1/spaces/{space}/notify");
        let path = path.as_str();
        let read = self.api_of("GET", path, None);
        let revision = if read.status == 200 {
            read.json()["revision"].to_string()
        } else {
            "0".to_owned()
        };
        let body = json!({ "url": NOTIFY_URL, "on": on }).to_string();
        let reply = common::http(
            self.hub.port,
            "PUT",
            &self.hub.host(),
            path,
            &[
                ("Authorization", &format!("Bearer {}", self.alice.token)),
                ("Content-Type", "application/json"),
                ("If-Match", &revision),
            ],
            Some(body.as_bytes()),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    }

    fn nightly_id(&self) -> openseat_types::id::SpaceId {
        self.hub.runtime.block_on(async {
            use openseat_store::repo::SpaceRepo;
            self.hub
                .app
                .store
                .space_by_name("nightly")
                .await
                .unwrap()
                .unwrap()
                .id
        })
    }

    fn events_of_nightly(&self, kind: &str) -> usize {
        let id = self.nightly_id();
        self.hub.runtime.block_on(async {
            use openseat_store::repo::EventRepo;
            self.hub
                .app
                .store
                .list_events(Some(id), None, 1000)
                .await
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == kind)
                .count()
        })
    }
}

#[test]
fn a_notification_is_cleared_by_a_review_of_the_first_strength_in_words() {
    let w = world_with_extra(NOTIFY_ON);
    let clear = || w.prepare_for("nightly", json!([{ "kind": "notify_clear" }]));
    // The Hub says which parts it has on, for the dashboard to show.
    let meta = w.hub.api("GET", "/api/v1/meta", None, None).json();
    assert_eq!(meta["features"], json!(["notifications"]));
    // None set: nothing to clear, as the route says.
    assert_eq!(code_of(&clear()), "notify.not_set");
    let set = w.set_notify("failure");
    assert_eq!(set["host"], "127.0.0.1");
    // The token itself may not clear it.
    let reply = call(
        &w.hub,
        "DELETE",
        "/api/v1/spaces/nightly/notify",
        &w.token,
        None,
    );
    assert_eq!(code_of(&reply), "auth.review_required");
    let reply = clear();
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "confirm");
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    // The words name the space and the host, and show neither the address
    // nor the secret.
    let page = w.page(&id).text();
    assert!(
        page.contains("The notification of the space nightly to 127.0.0.1 is cleared."),
        "{page}"
    );
    assert!(
        !page.contains("pathsecret") && !page.contains("oshn_") && !page.contains("https://127"),
        "{page}"
    );
    let kept = w.hub.api(
        "GET",
        "/api/v1/spaces/nightly/notify",
        Some(&w.hub.admin_person().token),
        None,
    );
    assert_eq!(kept.status, 200, "{}", kept.text());
    assert_eq!(w.events_of_nightly("notify.cleared"), 0);
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 303);
    let after = w.api_of("GET", "/api/v1/spaces/nightly/notify", None);
    assert_eq!(after.status, 404, "{}", after.text());
    assert_eq!(code_of(&after), "notify.not_set");
    // Recorded as the route records it.
    assert_eq!(w.events_of_nightly("notify.cleared"), 1);
    // A review is used once.
    assert_eq!(agree(&w.hub, &w.alice.cookie, &id).status, 409);
    // One clearing in a review.
    w.set_notify("failure");
    let twice = w.prepare_for(
        "nightly",
        json!([{ "kind": "notify_clear" }, { "kind": "notify_clear" }]),
    );
    assert_eq!(twice.status, 400, "{}", twice.text());
}

#[test]
fn a_notification_that_changed_since_refuses_its_clearing_and_stays() {
    let w = world_with_extra(NOTIFY_ON);
    w.set_notify("failure");
    let id = w.prepared_for("nightly", json!([{ "kind": "notify_clear" }]));
    // Someone changes it meanwhile (its revision moves).
    w.set_notify("always");
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
    let shown = w.api_of("GET", "/api/v1/spaces/nightly/notify", None);
    assert_eq!(shown.status, 200, "{}", shown.text());
    assert_eq!(shown.json()["on"], "always");
    assert_eq!(w.events_of_nightly("notify.cleared"), 0);
    // Cleared by another hand meanwhile: the review makes nothing either.
    let id = w.prepared_for("nightly", json!([{ "kind": "notify_clear" }]));
    let gone = w.api_of("DELETE", "/api/v1/spaces/nightly/notify", None);
    assert_eq!(gone.status, 204, "{}", gone.text());
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
}

#[test]
fn only_the_owner_prepares_the_clearing_of_a_notification() {
    use openseat_store::model::SpaceRole;
    let w = world_with_extra(NOTIFY_ON);
    w.set_notify("failure");
    let id = w.nightly_id();
    let bob = w.hub.person("bob", "publisher");
    let carol = w.hub.person("carol", "publisher");
    w.hub.grant_user(id, "bob", SpaceRole::Collaborator);
    w.hub.grant_user(id, "carol", SpaceRole::Viewer);
    let body = json!({ "space": "nightly", "return_to": "/",
                       "changes": [{ "kind": "notify_clear" }] });
    // A viewer and a collaborator may read the space but not clear what its
    // owner set (`DELETE` needs the owner): no review is made for them.
    for who in [&carol, &bob] {
        let theirs = token_of(&w.hub, &who.cookie);
        let reply = call(&w.hub, "POST", "/api/v1/reviews", &theirs, Some(&body));
        assert_eq!(reply.status, 403, "{}: {}", who.name, reply.text());
        assert_eq!(code_of(&reply), "auth.forbidden", "{}", reply.text());
    }
    // The owner may.
    let reply = w.prepare_for("nightly", json!([{ "kind": "notify_clear" }]));
    assert_eq!(reply.status, 201, "{}", reply.text());
}

#[test]
fn an_administrator_without_a_fresh_sign_in_cannot_prepare_the_clearing_of_anothers_notification() {
    let w = world_with_extra(NOTIFY_ON);
    w.set_notify("failure");
    let body = json!({ "space": "nightly", "return_to": "/",
                       "changes": [{ "kind": "notify_clear" }] });
    // An administrator who is no owner of the space reaches it by the role
    // alone: with no sign-in in the last fifteen minutes, they have no more
    // than their own account has (DB-25 (3)): nothing here.
    let stale = token_of(&w.hub, &unproven_cookie(&w.hub, "admin"));
    let reply = call(&w.hub, "POST", "/api/v1/reviews", &stale, Some(&body));
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code_of(&reply), "auth.fresh_signin_required");
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/notify", None)
            .status,
        200
    );
    // With a fresh sign-in they may, as on any space.
    let fresh = token_of(&w.hub, &w.hub.admin_person().cookie);
    let reply = call(&w.hub, "POST", "/api/v1/reviews", &fresh, Some(&body));
    assert_eq!(reply.status, 201, "{}", reply.text());
}

#[test]
fn a_notification_changed_between_the_check_and_the_clearing_is_not_cleared() {
    use openseat_store::repo::SpaceRepo;
    use openseat_types::api::hooks::NotifyOn;
    let w = world_with_extra(NOTIFY_ON);
    add_job_with(&w, "racing", None);
    w.set_notify_of("racing", "failure");
    let id = w.prepared_for("racing", json!([{ "kind": "notify_clear" }]));
    // Another hand changes the notification after the agreement's own check
    // has passed and before the deletion: the deletion is made on the
    // revision the review showed, in the store's one transaction.
    let app = w.hub.app.clone();
    let step: openseat_hub::api::notify::Step = Box::new(move || {
        let app = app.clone();
        Box::pin(async move {
            let space = app.store.space_by_name("racing").await.unwrap().unwrap();
            let shown = app.deployer.notify_settings(space.id).await.unwrap();
            let address = app
                .notifications
                .as_ref()
                .unwrap()
                .check(NOTIFY_URL)
                .await
                .unwrap();
            app.deployer
                .set_notify(
                    &space,
                    space.owner.user().unwrap(),
                    shown.revision,
                    &address,
                    NotifyOn::Always,
                )
                .await
                .unwrap();
        })
    });
    *openseat_hub::api::notify::BEFORE_CLEAR.lock().unwrap() = Some(("racing".to_owned(), step));
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
    let shown = w.api_of("GET", "/api/v1/spaces/racing/notify", None);
    assert_eq!(shown.status, 200, "{}", shown.text());
    assert_eq!(shown.json()["on"], "always");
    // The store itself refuses a stale revision and keeps the notification.
    let space = w.hub.runtime.block_on(async {
        w.hub
            .app
            .store
            .space_by_name("racing")
            .await
            .unwrap()
            .unwrap()
    });
    let stale = w.hub.runtime.block_on(w.hub.app.deployer.clear_notify(
        space.id,
        space.owner.user().unwrap(),
        Some((1, 0)),
    ));
    assert_eq!(
        stale.unwrap_err().code,
        openseat_types::ErrorCode::ConflictRevision
    );
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/racing/notify", None).status,
        200
    );
}

#[test]
fn an_owner_who_is_none_when_the_clearing_is_agreed_to_clears_nothing() {
    use openseat_store::repo::{SpaceRepo, UserRepo};
    let w = world_with_extra(NOTIFY_ON);
    w.set_notify("failure");
    let id = w.prepared_for("nightly", json!([{ "kind": "notify_clear" }]));
    // Ownership moves to another account meanwhile.
    w.hub.person("bob", "publisher");
    w.hub.runtime.block_on(async {
        let store = &w.hub.app.store;
        let mut space = store.space_by_name("nightly").await.unwrap().unwrap();
        space.owner = openseat_store::model::Owner::User(
            store.user_by_name("bob").await.unwrap().unwrap().id,
        );
        store.update_space(&space).await.unwrap();
    });
    let done = agree(&w.hub, &w.alice.cookie, &id);
    // Ownership moving suspends the notification, so it is not what the
    // review showed.
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
    let kept = w.hub.api(
        "GET",
        "/api/v1/spaces/nightly/notify",
        Some(&w.hub.admin_person().token),
        None,
    );
    assert_eq!(kept.status, 200, "{}", kept.text());
    assert_eq!(w.events_of_nightly("notify.cleared"), 0);
}

/// A session of `name` whose sign-in was proved `age_ms` ago.
fn proved_cookie(hub: &PlainHub, name: &str, age_ms: i64) -> String {
    use openseat_auth::session::CookieKind;
    use openseat_store::model::Session;
    use openseat_store::repo::UserRepo;
    use openseat_types::id::SessionId;
    let value = "p".repeat(43);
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
            signed_in_at: Some(now - age_ms),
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

/// A set-up of a stale administrator: an administrator whose sign-in is
/// fresh enough to prepare a review and runs out of its fifteen minutes
/// within two seconds. Returns the cookie and the dashboard token.
fn nearly_stale_admin(w: &World) -> (String, String) {
    let cookie = proved_cookie(&w.hub, "admin", 15 * 60_000 - 1_500);
    let token = token_of(&w.hub, &cookie);
    (cookie, token)
}

fn prepare_by(w: &World, token: &str, space: &str, changes: Value) -> String {
    let body = json!({ "space": space, "return_to": "/", "changes": changes });
    let reply = call(&w.hub, "POST", "/api/v1/reviews", token, Some(&body));
    assert_eq!(reply.status, 201, "{}", reply.text());
    reply.json()["id"].as_str().unwrap().to_owned()
}

fn after_the_fifteen_minutes() {
    std::thread::sleep(std::time::Duration::from_millis(2_200));
}

fn error_of_review(w: &World, token: &str, id: &str) -> Value {
    call(&w.hub, "GET", &format!("/api/v1/reviews/{id}"), token, None).json()["error"].clone()
}

#[test]
fn a_stale_administrator_who_is_only_a_collaborator_cannot_agree_to_what_is_the_owners() {
    use openseat_store::model::SpaceRole;
    let w = world_with_extra(NOTIFY_ON);
    w.set_notify("failure");
    let space = w.nightly_id();
    w.hub.grant_user(space, "admin", SpaceRole::Collaborator);
    let (cookie, token) = nearly_stale_admin(&w);
    let id = prepare_by(&w, &token, "nightly", json!([{ "kind": "notify_clear" }]));
    after_the_fifteen_minutes();
    let done = agree(&w.hub, &cookie, &id);
    assert_eq!(done.status, 403, "{}", done.text());
    assert_eq!(
        error_of_review(&w, &token, &id),
        "auth.fresh_signin_required"
    );
    assert_eq!(
        w.api_of("GET", "/api/v1/spaces/nightly/notify", None)
            .status,
        200
    );
    assert_eq!(w.events_of_nightly("notify.cleared"), 0);
}

#[test]
fn a_stale_administrator_who_owns_the_space_clears_it() {
    let w = world_with_extra(NOTIFY_ON);
    w.hub.add_space(
        "adminsjob",
        "admin",
        Visibility::Private,
        None,
        "script",
        T0 + 2,
    );
    let admin = w.hub.admin_person();
    let body = json!({ "url": NOTIFY_URL, "on": "failure" }).to_string();
    let set = common::http(
        w.hub.port,
        "PUT",
        &w.hub.host(),
        "/api/v1/spaces/adminsjob/notify",
        &[
            ("Authorization", &format!("Bearer {}", admin.token)),
            ("Content-Type", "application/json"),
            ("If-Match", "0"),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(set.status, 200, "{}", set.text());
    let (cookie, token) = nearly_stale_admin(&w);
    let id = prepare_by(&w, &token, "adminsjob", json!([{ "kind": "notify_clear" }]));
    after_the_fifteen_minutes();
    let done = agree(&w.hub, &cookie, &id);
    assert_eq!(done.status, 303, "{}", done.text());
    let gone = w.hub.api(
        "GET",
        "/api/v1/spaces/adminsjob/notify",
        Some(&admin.token),
        None,
    );
    assert_eq!(gone.status, 404, "{}", gone.text());
}

#[test]
fn a_stale_administrator_who_is_a_collaborator_agrees_to_what_a_collaborator_may() {
    use openseat_store::model::SpaceRole;
    let w = world_with_extra(NOTIFY_ON);
    let space = w.nightly_id();
    w.hub.grant_user(space, "admin", SpaceRole::Collaborator);
    let (cookie, token) = nearly_stale_admin(&w);
    let id = prepare_by(
        &w,
        &token,
        "nightly",
        json!([{ "kind": "settings", "settings": { "capacity": { "max_instances": 3 } } }]),
    );
    after_the_fifteen_minutes();
    let done = agree(&w.hub, &cookie, &id);
    assert_eq!(done.status, 303, "{}", done.text());
}

#[test]
fn a_stale_administrator_with_no_part_in_the_space_is_refused_and_a_proof_makes_them_fresh() {
    let w = world_with_extra(NOTIFY_ON);
    let strong_change = json!([{ "kind": "delete_space" }]);
    // Of the first strength: refused once their fifteen minutes ran out.
    let (cookie, token) = nearly_stale_admin(&w);
    let id = prepare_by(
        &w,
        &token,
        "report",
        json!([{ "kind": "settings", "settings": { "capacity": { "max_instances": 3 } } }]),
    );
    // Strong: agreed to with the password, which is a proof of the same
    // sign-in as a fresh one.
    let strong = prepare_by(&w, &token, "report", strong_change);
    after_the_fifteen_minutes();
    let done = agree(&w.hub, &cookie, &id);
    assert_eq!(done.status, 403, "{}", done.text());
    assert_eq!(
        error_of_review(&w, &token, &id),
        "auth.fresh_signin_required"
    );
    let done = agree_strong(&w.hub, &cookie, &strong, PASSWORD, "report");
    assert_eq!(done.status, 303, "{}", done.text());
    let read = call(
        &w.hub,
        "GET",
        &format!("/api/v1/reviews/{strong}"),
        &token,
        None,
    );
    assert_eq!(read.json()["state"], "done", "{}", read.text());
}

#[test]
fn a_collaborator_cannot_prepare_the_deletion_of_a_space() {
    use openseat_store::model::SpaceRole;
    let w = world_with_extra(NOTIFY_ON);
    let bob = w.hub.person("bob", "publisher");
    w.hub
        .grant_user(w.nightly_id(), "bob", SpaceRole::Collaborator);
    let theirs = token_of(&w.hub, &bob.cookie);
    let body = json!({ "space": "nightly", "return_to": "/",
                       "changes": [{ "kind": "delete_space" }] });
    let reply = call(&w.hub, "POST", "/api/v1/reviews", &theirs, Some(&body));
    assert_eq!(reply.status, 403, "{}", reply.text());
}

#[test]
fn a_collaborator_learns_nothing_of_the_access_from_a_review_of_it() {
    use openseat_store::model::SpaceRole;
    let w = world_with_extra(NOTIFY_ON);
    let bob = w.hub.person("bob", "publisher");
    w.hub
        .grant_user(w.nightly_id(), "bob", SpaceRole::Collaborator);
    let theirs = token_of(&w.hub, &bob.cookie);
    // Whether the guess matches the space's access or not, the answer is
    // the same refusal: the access is read only once the owner asks.
    for guess in [
        json!({ "kind": "access", "visibility": "public", "rules": [] }),
        json!({ "kind": "access", "visibility": "all_users", "rules": [] }),
    ] {
        let body = json!({ "space": "nightly", "return_to": "/", "changes": [guess] });
        let reply = call(&w.hub, "POST", "/api/v1/reviews", &theirs, Some(&body));
        assert_eq!(reply.status, 403, "{}", reply.text());
        assert!(
            !reply.text().contains("access the space has"),
            "{}",
            reply.text()
        );
    }
}

#[test]
fn a_notification_cleared_and_set_again_between_the_check_and_the_clearing_is_not_cleared() {
    use openseat_store::repo::SpaceRepo;
    use openseat_types::api::hooks::NotifyOn;
    let w = world_with_extra(NOTIFY_ON);
    add_job_with(&w, "again", None);
    w.set_notify_of("again", "failure");
    let id = w.prepared_for("again", json!([{ "kind": "notify_clear" }]));
    // In the gap: cleared, and set again to the same host: its revision is 1
    // again, as the review's was.
    let app = w.hub.app.clone();
    let step: openseat_hub::api::notify::Step = Box::new(move || {
        let app = app.clone();
        Box::pin(async move {
            let space = app.store.space_by_name("again").await.unwrap().unwrap();
            app.deployer
                .clear_notify(space.id, space.owner.user().unwrap(), None)
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let address = app
                .notifications
                .as_ref()
                .unwrap()
                .check(NOTIFY_URL)
                .await
                .unwrap();
            let shown = app
                .deployer
                .set_notify(
                    &space,
                    space.owner.user().unwrap(),
                    0,
                    &address,
                    NotifyOn::Failure,
                )
                .await
                .unwrap();
            assert_eq!(shown.revision, 1);
        })
    });
    *openseat_hub::api::notify::BEFORE_CLEAR.lock().unwrap() = Some(("again".to_owned(), step));
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert_eq!(w.review(&id).json()["error"], "review.object_changed");
    let shown = w.api_of("GET", "/api/v1/spaces/again/notify", None);
    assert_eq!(shown.status, 200, "{}", shown.text());
    assert_eq!(shown.json()["revision"], 1);
}

// ---- a rollback ------------------------------------------------------------

/// Two kept versions of `report`, both built on the Hub's backend, the second
/// serving; a third built on no backend, which cannot be activated. Answers
/// the ids of the three.
fn kept_versions(w: &World) -> [openseat_types::id::VersionId; 3] {
    kept_versions_with(w, json!({}), json!({}))
}

/// As `kept_versions`, with the settings the first version was deployed with
/// and the settings the space has now (as the JSON of `SpaceSettings`).
fn kept_versions_with(
    w: &World,
    of_version: Value,
    of_space: Value,
) -> [openseat_types::id::VersionId; 3] {
    kept_versions_of(w, "report", of_version, of_space)
}

/// As `kept_versions_with`, for the space `name`.
fn kept_versions_of(
    w: &World,
    name: &str,
    of_version: Value,
    of_space: Value,
) -> [openseat_types::id::VersionId; 3] {
    use openseat_store::conformance::{bundle, version};
    use openseat_store::repo::{BackendRepo, DeploymentRepo, SpaceRepo};
    w.hub.runtime.block_on(async {
        let store = &w.hub.app.store;
        let mut space = store.space_by_name(name).await.unwrap().expect("the space");
        let bundle = bundle(&space, &"a".repeat(64));
        store.insert_bundle(&bundle).await.unwrap();
        let mut ids = Vec::new();
        for (n, backend) in [Some("testing"), Some("testing"), None]
            .into_iter()
            .enumerate()
        {
            let mut made = version(&bundle);
            made.backend = backend.map(str::to_owned);
            if n == 0 {
                made.settings = serde_json::from_value(of_version.clone()).expect("settings");
            }
            store.insert_version(&made).await.unwrap();
            ids.push(made.id);
        }
        space.active_version_id = Some(ids[1]);
        space.settings = serde_json::from_value(of_space.clone()).expect("settings");
        store.update_space(&space).await.unwrap();
        store
            .record_space_backend(space.id, "testing")
            .await
            .unwrap();
        [ids[0], ids[1], ids[2]]
    })
}

#[test]
fn a_rollback_is_a_review_of_the_first_strength_by_itself_in_words() {
    let w = world();
    kept_versions(&w);
    let reply = w.prepare(json!([{ "kind": "rollback", "version": 1 }]));
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "confirm", "{}", reply.text());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let page = w.page(&id).text();
    assert!(
        page.contains("goes back to version 1, which serves instead of version 2"),
        "{page}"
    );
    assert!(page.contains("deployed with come back"), "{page}");
    // The settings the space has are kept when the review says so.
    let kept = w.prepared(json!([{ "kind": "rollback", "version": 1, "keep_settings": true }]));
    let page = w.page(&kept).text();
    assert!(page.contains("keeps the settings it has now"), "{page}");

    // One button; the deployer takes the rollback, so the review is begun.
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(w.review(&id).json()["state"], "begun");
    // The deployer was given a rollback of the space, to version 1 by its id
    // (it has no environment here, so it ends as a failed change; what a
    // rollback makes is the deployer's own tests').
    let changes = rollbacks_of(&w);
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(
        changes[0].user_id,
        w.hub.runtime.block_on(async {
            use openseat_store::repo::UserRepo;
            w.hub
                .app
                .store
                .user_by_name("alice")
                .await
                .unwrap()
                .unwrap()
                .id
        })
    );
}

/// The changes of the space `report` that are rollbacks.
fn rollbacks_of(w: &World) -> Vec<openseat_store::model::Change> {
    use openseat_store::repo::{DeploymentRepo, SpaceRepo};
    w.hub.runtime.block_on(async {
        let store = &w.hub.app.store;
        let space = store.space_by_name("report").await.unwrap().unwrap();
        store
            .list_changes(space.id, None, 50)
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == openseat_store::model::ChangeKind::Rollback)
            .collect()
    })
}

#[test]
fn a_rollback_the_route_would_refuse_is_refused_when_the_review_is_prepared() {
    let w = world();
    kept_versions(&w);
    // A number the space does not keep.
    let reply = w.prepare(json!([{ "kind": "rollback", "version": 9 }]));
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert_eq!(code_of(&reply), "request.not_found");
    // The version that serves: nothing to roll back.
    let reply = w.prepare(json!([{ "kind": "rollback", "version": 2 }]));
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(
        reply.text().contains("nothing to roll back"),
        "{}",
        reply.text()
    );
    // A version built on no backend is not activated here.
    let reply = w.prepare(json!([{ "kind": "rollback", "version": 3 }]));
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code_of(&reply), "backend.mismatch");
    // The rollback is the only change of its review.
    let reply = w.prepare(json!([
        { "kind": "rollback", "version": 1 },
        { "kind": "secret_delete", "name": "KEY" }
    ]));
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.text().contains("only change"), "{}", reply.text());
    // A viewer may not prepare one.
    let bob = w.hub.person("bob", "publisher");
    let space = w.hub.runtime.block_on(async {
        use openseat_store::repo::SpaceRepo;
        w.hub
            .app
            .store
            .space_by_name("report")
            .await
            .unwrap()
            .unwrap()
            .id
    });
    w.hub
        .grant_user(space, "bob", openseat_store::model::SpaceRole::Viewer);
    let bob_token = token_of(&w.hub, &bob.cookie);
    let body = json!({
        "space": "report", "changes": [{ "kind": "rollback", "version": 1 }], "return_to": "/"
    });
    let reply = call(&w.hub, "POST", "/api/v1/reviews", &bob_token, Some(&body));
    assert_eq!(reply.status, 403, "{}", reply.text());
}

#[test]
fn a_rollback_whose_versions_moved_since_is_refused_and_makes_nothing() {
    let w = world();
    let ids = kept_versions(&w);
    let id = w.prepared(json!([{ "kind": "rollback", "version": 1 }]));
    // Meanwhile the space is rolled back by someone else: version 1 serves.
    w.hub.runtime.block_on(async {
        use openseat_store::repo::SpaceRepo;
        let mut space = w
            .hub
            .app
            .store
            .space_by_name("report")
            .await
            .unwrap()
            .unwrap();
        space.active_version_id = Some(ids[0]);
        w.hub.app.store.update_space(&space).await.unwrap();
    });
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    assert!(
        done.text().contains("changed after this review"),
        "{}",
        done.text()
    );
    let review = w.review(&id).json();
    assert_eq!(review["state"], "failed");
    assert_eq!(review["error"], "review.object_changed");
}

#[test]
fn a_rollback_names_each_setting_it_changes_and_what_it_keeps() {
    let w = world();
    kept_versions_with(
        &w,
        json!({ "capacity": { "max_instances": 2 } }),
        json!({ "capacity": { "max_instances": 4 } }),
    );
    let restored = w.prepare(json!([{ "kind": "rollback", "version": 1 }]));
    assert_eq!(restored.status, 201, "{}", restored.text());
    assert_eq!(
        restored.json()["strength"],
        "confirm",
        "{}",
        restored.text()
    );
    let id = restored.json()["id"].as_str().unwrap().to_owned();
    let page = w.page(&id).text();
    assert!(
        page.contains("The setting capacity.max_instances changes from 4 to 2."),
        "{page}"
    );
    assert!(!page.contains("keeps the settings it has now"), "{page}");
    assert!(!page.contains("Git source"), "{page}");
    let kept = w.prepared(json!([{ "kind": "rollback", "version": 1, "keep_settings": true }]));
    let page = w.page(&kept).text();
    assert!(page.contains("keeps the settings it has now"), "{page}");
    assert!(!page.contains("max_instances"), "{page}");
}

#[test]
fn a_rollback_that_restores_a_strong_key_is_strong_and_names_the_key() {
    let w = world();
    kept_versions_with(
        &w,
        json!({ "launch": { "env": { "GREETING": "one" } } }),
        json!({}),
    );
    let reply = w.prepare(json!([{ "kind": "rollback", "version": 1 }]));
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["strength"], "strong", "{}", reply.text());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let page = w.page(&id).text();
    assert!(
        page.contains("The setting launch.env.GREETING changes from the default to one."),
        "{page}"
    );
    assert!(page.contains("name=\"password\""), "{page}");
    // The button alone does not make it.
    let bare = agree_bare(&w.hub, &w.alice.cookie, &id);
    assert_ne!(bare.status, 303, "{}", bare.text());
    assert!(rollbacks_of(&w).is_empty());
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(rollbacks_of(&w).len(), 1);
    // Keeping the settings leaves the key where it is: the first strength.
    let kept = w.prepare(json!([{ "kind": "rollback", "version": 1, "keep_settings": true }]));
    assert_eq!(kept.json()["strength"], "confirm", "{}", kept.text());
}

#[test]
fn a_rollback_by_a_collaborator_demoted_before_the_agreement_is_refused() {
    let w = world();
    kept_versions(&w);
    let bob = w.hub.person("bob", "publisher");
    let space = w.hub.runtime.block_on(async {
        use openseat_store::repo::SpaceRepo;
        w.hub
            .app
            .store
            .space_by_name("report")
            .await
            .unwrap()
            .unwrap()
            .id
    });
    w.hub
        .grant_user(space, "bob", openseat_store::model::SpaceRole::Collaborator);
    let bob_token = token_of(&w.hub, &bob.cookie);
    let body = json!({
        "space": "report", "changes": [{ "kind": "rollback", "version": 1 }], "return_to": "/"
    });
    let reply = call(&w.hub, "POST", "/api/v1/reviews", &bob_token, Some(&body));
    assert_eq!(reply.status, 201, "{}", reply.text());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    // Demoted to viewer before the button.
    w.hub
        .grant_user(space, "bob", openseat_store::model::SpaceRole::Viewer);
    let done = agree(&w.hub, &bob.cookie, &id);
    assert_eq!(done.status, 403, "{}", done.text());
    assert!(rollbacks_of(&w).is_empty());
    let row = w.row(&id);
    assert!(
        row.outcome.is_some_and(|o| o != "done" && o != "begun"),
        "the review ended with no outcome of a refusal"
    );
}

#[test]
fn a_rollback_is_refused_when_another_change_of_the_space_is_not_over() {
    let w = world();
    kept_versions(&w);
    let id = w.prepared(json!([{ "kind": "rollback", "version": 1 }]));
    w.hub.runtime.block_on(async {
        use openseat_store::model::{ChangeKind, ChangeState};
        use openseat_store::repo::{DeploymentRepo, SpaceRepo, UserRepo};
        let store = &w.hub.app.store;
        let space = store.space_by_name("report").await.unwrap().unwrap();
        let alice = store.user_by_name("alice").await.unwrap().unwrap();
        let mut pending = openseat_store::conformance::change(&space, &alice, ChangeKind::Restart);
        pending.state = ChangeState::Pending;
        store.insert_change(&pending).await.unwrap();
    });
    let done = agree(&w.hub, &w.alice.cookie, &id);
    assert_eq!(done.status, 409, "{}", done.text());
    let review = w.review(&id).json();
    assert_eq!(review["state"], "failed");
    assert_eq!(review["error"], "review.object_changed");
    assert!(rollbacks_of(&w).is_empty());
}

#[test]
fn the_dashboards_token_may_not_activate_a_version_itself() {
    let w = world();
    kept_versions(&w);
    let reply = call(
        &w.hub,
        "POST",
        "/api/v1/spaces/report/versions/1/activate",
        &w.token,
        Some(&json!({})),
    );
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code_of(&reply), "auth.review_required");
    assert!(rollbacks_of(&w).is_empty());
}

/// Changes the settings of `report` as another person would, through the
/// store; answers whether its revision moved.
fn change_settings_of_report(w: &World, capacity: u32) -> bool {
    use openseat_store::repo::SpaceRepo;
    w.hub.runtime.block_on(async {
        let store = &w.hub.app.store;
        let mut space = store.space_by_name("report").await.unwrap().unwrap();
        let before = space.revision;
        space.settings.capacity.max_instances = Some(capacity);
        store.update_space(&space).await.unwrap();
        store
            .space_by_name("report")
            .await
            .unwrap()
            .unwrap()
            .revision
            != before
    })
}

#[test]
fn a_rollback_that_brings_settings_back_is_refused_when_the_space_changed_since() {
    let w = world();
    kept_versions_with(
        &w,
        json!({ "capacity": { "max_instances": 2 } }),
        json!({ "capacity": { "max_instances": 4 } }),
    );
    let brings = w.prepared(json!([{ "kind": "rollback", "version": 1 }]));
    let keeps = w.prepared(json!([{ "kind": "rollback", "version": 1, "keep_settings": true }]));
    assert!(change_settings_of_report(&w, 5), "the revision moves");
    let done = agree(&w.hub, &w.alice.cookie, &brings);
    assert_eq!(done.status, 409, "{}", done.text());
    let review = w.review(&brings).json();
    assert_eq!(review["error"], "review.object_changed", "{review}");
    assert!(rollbacks_of(&w).is_empty());
    // The settings it keeps are not those it showed: an unrelated change of
    // them does not stop it.
    let done = agree(&w.hub, &w.alice.cookie, &keeps);
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(rollbacks_of(&w).len(), 1);
}

#[test]
fn a_rollback_says_what_the_settings_that_come_back_do_to_the_owners_approval() {
    let w = world();
    kept_versions_with(
        &w,
        json!({ "capacity": { "max_instances": 2 } }),
        json!({ "capacity": { "max_instances": 4 } }),
    );
    let id = w.prepared(json!([{ "kind": "rollback", "version": 1 }]));
    let page = w.page(&id).text();
    assert!(
        page.contains("change what the owner approved (capacity.max_instances)"),
        "{page}"
    );
    assert!(
        page.contains("the rollback approves the state it makes"),
        "{page}"
    );
    // Settings kept: nothing of the approval is said.
    let kept = w.prepared(json!([{ "kind": "rollback", "version": 1, "keep_settings": true }]));
    assert!(!w.page(&kept).text().contains("the owner approved"));
}

// ------------------------------------------ one permission for each change

/// A space role made through the API, and its key.
fn space_role(
    hub: &PlainHub,
    name: &str,
    permissions: &[&str],
) -> openseat_store::model::SpaceRole {
    use openseat_store::repo::RoleRepo;
    use openseat_types::permissions::RoleKind;
    let body = json!({ "kind": "space", "name": name, "permissions": permissions });
    let made = hub.api(
        "POST",
        "/api/v1/roles",
        Some(&hub.admin),
        Some(&body.to_string()),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let row = hub
        .runtime
        .block_on(hub.app.store.role_by_name(RoleKind::Space, name))
        .unwrap()
        .unwrap();
    openseat_store::model::SpaceRole::parse(&row.key).unwrap()
}

/// `pub-owner` with the spaces `sales` and `other`, each with kept versions,
/// and `pub-plain` and `vwr` with a dashboard token each.
struct Cast {
    w: World,
    sales: openseat_types::id::SpaceId,
    plain: (String, String),
    vwr: (String, String),
}

fn cast() -> Cast {
    cast_with(ON)
}

fn cast_with(config: &str) -> Cast {
    let w = world_of(config);
    let _ = w.hub.person("pub-owner", "publisher");
    let plain = w.hub.person("pub-plain", "publisher").cookie;
    let vwr = w.hub.person("vwr", "viewer").cookie;
    let sales = w.hub.add_space(
        "sales",
        "pub-owner",
        Visibility::Private,
        None,
        "fastapi",
        T0 + 2,
    );
    w.hub.add_space(
        "other",
        "pub-owner",
        Visibility::Private,
        None,
        "fastapi",
        T0 + 3,
    );
    let token = |cookie: String| {
        let token = token_of(&w.hub, &cookie);
        (cookie, token)
    };
    let (plain, vwr) = (token(plain), token(vwr));
    Cast {
        w,
        sales,
        plain,
        vwr,
    }
}

impl Cast {
    fn try_in(&self, token: &str, space: &str, change: &Value) -> Reply {
        let body = json!({ "space": space, "changes": [change], "return_to": "/" });
        call(&self.w.hub, "POST", "/api/v1/reviews", token, Some(&body))
    }

    /// The names of the secrets of `sales`, as the store has them.
    fn secrets_of_sales(&self) -> Vec<String> {
        use openseat_store::repo::AccessRepo;
        self.w
            .hub
            .runtime
            .block_on(self.w.hub.app.store.list_secrets(self.sales))
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect()
    }
}

#[test]
fn a_custom_role_prepares_what_its_permission_covers_and_no_more() {
    let c = cast();
    let hub = &c.w.hub;
    let editor = space_role(
        hub,
        "secrets-editor",
        &["space.open", "space.settings.read", "space.secrets.edit"],
    );
    let deployer = space_role(
        hub,
        "deployer",
        &[
            "space.open",
            "space.deployments.read",
            "space.settings.read",
            "space.deploy",
        ],
    );
    hub.grant_user(c.sales, "pub-plain", editor);
    hub.grant_user(c.sales, "vwr", deployer);
    let secret = json!({ "kind": "secret_set", "name": "API_KEY", "value": "v" });
    let rollback = json!({ "kind": "rollback", "version": 1 });
    let settings =
        json!({ "kind": "settings", "settings": { "capacity": { "max_instances": 3 } } });
    let forbidden = |token: &str, change: &Value, perm: &str| {
        let reply = c.try_in(token, "sales", change);
        assert_eq!(reply.status, 403, "{change}: {}", reply.text());
        assert_eq!(code_of(&reply), "auth.forbidden", "{change}");
        assert!(reply.text().contains(perm), "{change}: {}", reply.text());
    };
    // Everything but the secret is another permission's.
    let (_, plain) = &c.plain;
    for (change, perm) in [
        (settings.clone(), "space.settings.edit"),
        (rollback.clone(), "space.deploy"),
        (
            json!({ "kind": "schedule_set", "schedule": "0 7 * * *" }),
            "space.schedule.edit",
        ),
        (
            json!({ "kind": "mail_set", "on_failure": ["owner"] }),
            "space.notifications.manage",
        ),
        (
            json!({ "kind": "access", "visibility": "public", "rules": [] }),
            "space.access.manage",
        ),
        (json!({ "kind": "delete_space" }), "space.delete"),
        (
            json!({ "kind": "address_add", "value": "s2" }),
            "space.addresses.manage",
        ),
    ] {
        forbidden(plain, &change, perm);
    }
    // Beside another change, every one is asked.
    let body = json!({ "space": "sales", "changes": [secret, settings], "return_to": "/" });
    let both = call(hub, "POST", "/api/v1/reviews", plain, Some(&body));
    assert_eq!(both.status, 403, "{}", both.text());
    assert_eq!(c.secrets_of_sales(), Vec::<String>::new());

    // The secret is prepared, agreed to and there.
    let made = c.try_in(plain, "sales", &secret);
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    let done = agree_strong(hub, &c.plain.0, &id, PASSWORD, "sales");
    assert_eq!(done.status, 303, "{}", done.text());
    let mut tries = 0;
    while c.secrets_of_sales().is_empty() && tries < 50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        tries += 1;
    }
    assert_eq!(c.secrets_of_sales(), ["API_KEY"]);

    // The reach of a viewer account is the role `viewer`: a rule that deploys
    // gives it no more than that.
    kept_versions_of(&c.w, "sales", json!({}), json!({}));
    let (_, vwr) = &c.vwr;
    forbidden(vwr, &rollback, "space.deploy");
    // A role that deploys changes the version that serves, and no secret.
    hub.grant_user(c.sales, "pub-plain", deployer);
    let made = c.try_in(plain, "sales", &rollback);
    assert_eq!(made.status, 201, "{}", made.text());
    forbidden(plain, &secret, "space.secrets.edit");

    // A space neither of them reaches answers as one that does not exist.
    for token in [plain, vwr] {
        for change in [&secret, &rollback] {
            let reply = c.try_in(token, "other", change);
            assert_eq!(reply.status, 404, "{change}: {}", reply.text());
        }
    }
}

#[test]
fn a_role_that_lost_the_permission_before_the_agreement_changes_nothing() {
    let c = cast();
    let hub = &c.w.hub;
    let editor = space_role(hub, "secrets-editor", &["space.open", "space.secrets.edit"]);
    let reader = space_role(hub, "log-reader", &["space.open", "space.logs.read"]);
    hub.grant_user(c.sales, "pub-plain", editor);
    let secret = json!({ "kind": "secret_set", "name": "API_KEY", "value": "v" });
    let made = c.try_in(&c.plain.1, "sales", &secret);
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    hub.grant_user(c.sales, "pub-plain", reader);
    let failed = agree_strong(hub, &c.plain.0, &id, PASSWORD, "sales");
    assert_eq!(failed.status, 403, "{}", failed.text());
    assert!(
        failed.text().contains("space.secrets.edit"),
        "{}",
        failed.text()
    );
    assert_eq!(c.secrets_of_sales(), Vec::<String>::new());
}

/// What setting the access would refuse for a rule beyond the person is
/// refused when the review is prepared, not after the password.
#[test]
fn a_rule_beyond_the_person_is_refused_when_the_access_is_prepared() {
    use openseat_store::model::SpaceRole;
    let c = cast();
    let hub = &c.w.hub;
    let keeper = space_role(
        hub,
        "access-keeper",
        &[
            "space.open",
            "space.runs.read",
            "space.access.read",
            "space.access.manage",
        ],
    );
    let _ = hub.person("mia", "viewer");
    hub.grant_user(c.sales, "pub-plain", keeper);
    hub.grant_user(c.sales, "vwr", SpaceRole::Collaborator);
    let rule = |name: &str, role: &str| json!({ "principal_kind": "user", "principal": name, "role": role });
    let access =
        |rules: Value| json!({ "kind": "access", "visibility": "private", "rules": rules });
    let mine = rule("pub-plain", "access-keeper");
    let theirs = rule("vwr", "collaborator");
    for (what, rules) in [
        (
            "less for one who holds more",
            json!([mine, rule("vwr", "viewer")]),
        ),
        ("taken from one who holds more", json!([mine])),
        (
            "more than their own",
            json!([mine, theirs, rule("mia", "collaborator")]),
        ),
    ] {
        let reply = c.try_in(&c.plain.1, "sales", &access(rules));
        assert_eq!(reply.status, 403, "{what}: {}", reply.text());
        assert_eq!(code_of(&reply), "role.not_held", "{what}");
    }
    let within = c.try_in(
        &c.plain.1,
        "sales",
        &access(json!([mine, theirs, rule("mia", "viewer")])),
    );
    assert_eq!(within.status, 201, "{}", within.text());
}

/// Gives the first kept version of `sales` an uploaded program, as the Hub
/// stores one that it checked.
fn first_version_uploaded(c: &Cast) {
    use openseat_store::conformance::{bundle, environment, version};
    use openseat_store::model::EnvironmentKind;
    use openseat_store::repo::{BackendRepo, DeploymentRepo, EnvironmentRepo, SpaceRepo};
    use openseat_types::plan::VersionPlan;
    c.w.hub.runtime.block_on(async {
        let store = &c.w.hub.app.store;
        let mut space = store.space(c.sales).await.unwrap().unwrap();
        let bundle = bundle(&space, &"a".repeat(64));
        store.insert_bundle(&bundle).await.unwrap();
        let mut row = environment(&"b".repeat(64));
        row.kind = EnvironmentKind::PrebuiltBinary;
        row.private_space_id = Some(c.sales);
        store.insert_environment(&row).await.unwrap();
        let mut first = version(&bundle);
        let VersionPlan::Service(plan) = &mut first.plan else {
            panic!("a service")
        };
        plan.launch.command = vec!["{env}/bin/hello".to_owned()];
        plan.defaults.capacity.slots_per_instance = Some(10);
        plan.environment = serde_json::from_value(json!({
            "kind": "prebuilt_binary", "path": "dist/hello", "checked": {
                "sha256": "0".repeat(64), "size": 1, "arch": "x86_64", "linking": "static",
            }
        }))
        .unwrap();
        first.environment_id = Some(row.id);
        for made in [&mut first, &mut version(&bundle)] {
            made.backend = Some("testing".to_owned());
            store.insert_version(made).await.unwrap();
            space.active_version_id = Some(made.id);
        }
        store.update_space(&space).await.unwrap();
        store
            .record_space_backend(space.id, "testing")
            .await
            .unwrap();
    });
}

/// Of the changes of a review only a rollback puts a version into service. It
/// is refused where the route would refuse it: when it is prepared, and
/// again when it is agreed to, by what the person's roles give then.
#[test]
fn a_review_gives_its_persons_right_and_no_more() {
    let c = cast_with(&format!("{ON}[rust]\nallow_binary = true\n"));
    let hub = &c.w.hub;
    first_version_uploaded(&c);
    let collaborator = openseat_store::model::SpaceRole::Collaborator;
    let binaries = space_role(
        hub,
        "binary-deployer",
        &["space.open", "space.deploy", "space.deploy_binary"],
    );
    let back = json!({ "kind": "rollback", "version": 1 });
    let refused = |reply: &Reply| {
        assert_eq!(reply.status, 403, "{}", reply.text());
        assert!(
            reply.text().contains("space.deploy_binary"),
            "{}",
            reply.text()
        );
    };
    hub.grant_user(c.sales, "pub-plain", collaborator);
    let reply = c.try_in(&c.plain.1, "sales", &back);
    refused(&reply);
    assert_eq!(code_of(&reply), "binary.not_allowed");

    // With the right it is prepared; it is lost before the button.
    hub.grant_user(c.sales, "pub-plain", binaries);
    let made = c.try_in(&c.plain.1, "sales", &back);
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    hub.grant_user(c.sales, "pub-plain", collaborator);
    refused(&agree(hub, &c.plain.0, &id));
    let changes = || {
        use openseat_store::repo::DeploymentRepo;
        hub.runtime
            .block_on(hub.app.store.list_changes(c.sales, None, 10))
            .unwrap()
    };
    assert!(changes().is_empty(), "{:?}", changes());

    // Who keeps the right rolls back.
    hub.grant_user(c.sales, "pub-plain", binaries);
    let made = c.try_in(&c.plain.1, "sales", &back);
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    let done = agree(hub, &c.plain.0, &id);
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(changes().len(), 1);
}
