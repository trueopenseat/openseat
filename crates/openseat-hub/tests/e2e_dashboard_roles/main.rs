//! The dashboard and the roles of the Hub in a real browser (design
//! `roles.md` §9): the parts and the buttons follow the person's permissions,
//! and roles are given, made, changed and deleted by reviews. One module for
//! each part of the dashboard, each with its driver script in
//! `tests/browser/`; what they share is here.
//!
//! Needs Node with Playwright and its Chromium, as `e2e_dashboard_browser.rs`
//! does. Without them a test fails; `OPENSEAT_SKIP_BROWSER_TESTS=1` skips it
//! and says so.

#[path = "../common/browser.rs"]
mod browser;
#[path = "../common/mod.rs"]
mod common;
#[path = "../common/plain_hub.rs"]
mod plain_hub;

mod access;
mod people;
mod roles;
mod server;
mod spaces;
mod tokens;

use common::http;
use plain_hub::PlainHub;
use serde_json::{Value, json};

/// The dashboard on its own host name.
pub const ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.localhost\"\n";

/// A role made through the API by the administrator. `more` is an object with
/// further fields of the request (`description`, `reach`, `every_space`), or
/// `null`.
pub fn role(hub: &PlainHub, kind: &str, name: &str, permissions: &[&str], more: Value) {
    let mut body = json!({"kind": kind, "name": name, "permissions": permissions});
    if let Value::Object(more) = more {
        body.as_object_mut().unwrap().extend(more);
    }
    let made = hub.api(
        "POST",
        "/api/v1/roles",
        Some(&hub.admin),
        Some(&body.to_string()),
    );
    assert_eq!(made.status, 201, "{}", made.text());
}

/// A rule in a space with a role by name, through `PUT /access` as the
/// administrator. `principal` is the kind (`user` or `group`) and the name. A
/// rule the principal has already is replaced; the others stay.
pub fn rule(hub: &PlainHub, space: &str, principal: (&str, &str), role: &str) {
    let path = format!("/api/v1/spaces/{space}/access");
    let now = hub.api("GET", &path, Some(&hub.admin), None);
    assert_eq!(now.status, 200, "{}", now.text());
    let now = now.json();
    let (kind, name) = principal;
    let mut rules = now["rules"].as_array().unwrap().clone();
    rules.retain(|r| r["principal_kind"] != kind || r["principal"] != name);
    rules.push(json!({"principal_kind": kind, "principal": name, "role": role}));
    let body = json!({"visibility": now["visibility"], "rules": rules}).to_string();
    let put = http(
        hub.port,
        "PUT",
        &hub.host(),
        &path,
        &[
            ("Authorization", &format!("Bearer {}", hub.admin)),
            ("Content-Type", "application/json"),
            ("If-Match", &now["revision"].to_string()),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(put.status, 200, "{}", put.text());
}

/// The input every script takes: `hub` and `dashboard` (the two origins),
/// `cookies` (an object: the name of a person and the session cookie,
/// `name=value`) and `password`, which is the same for everyone. A test adds
/// what its script needs besides: `input["space"] = json!("sales")`.
pub fn input(hub: &PlainHub, cookies: &[(&str, &str)]) -> Value {
    let cookies: serde_json::Map<String, Value> = cookies
        .iter()
        .map(|(name, cookie)| ((*name).to_owned(), json!(cookie)))
        .collect();
    json!({
        "hub": hub.origin(),
        "dashboard": format!("http://dash.localhost:{}", hub.port),
        "cookies": cookies,
        "password": plain_hub::PASSWORD,
    })
}

/// The cookie of a session of `name` that signed in `minutes` ago by proof.
/// After 15 minutes the sign-in is no longer fresh.
pub fn cookie_aged(hub: &PlainHub, name: &str, minutes: i64) -> String {
    use openseat_auth::session::CookieKind;
    use openseat_store::model::Session;
    use openseat_store::repo::{SessionRepo, UserRepo};
    use openseat_types::id::SessionId;
    let id = SessionId::new();
    // 43 characters, as a session's value has, and another one for each call.
    let value = format!("{:o<43}", id.to_string().replace('-', ""));
    hub.runtime.block_on(async {
        let user = hub.app.store.user_by_name(name).await.unwrap().unwrap();
        let now = hub.app.now();
        let session = Session {
            id,
            created_at: now,
            updated_at: now,
            revision: 1,
            user_id: user.id,
            value_hash: openseat_secrets::token_hash(&value),
            expires_at: now + 3_600_000,
            last_seen_at: now,
            signed_in_at: Some(now - minutes * 60_000),
            not_after: None,
        };
        hub.app.store.insert_session(&session).await.unwrap();
    });
    let cookie = hub
        .app
        .auth
        .cookies()
        .set(CookieKind::Session, &value, false)
        .unwrap();
    cookie.split(';').next().unwrap().to_owned()
}

/// What the browser's console may hold, given what the test provoked.
/// Chromium puts each refused request there, so its list is exact; the others
/// print no such line, so they must only show nothing that was not provoked.
pub fn complaints_are(seen: &Value, mut expected: Vec<String>) {
    let mut got: Vec<String> = seen["console_errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap().to_owned())
        .collect();
    got.sort();
    expected.sort();
    if seen["browser_name"] == "chromium" {
        assert_eq!(got, expected, "{seen}");
    } else {
        assert!(got.iter().all(|e| expected.contains(e)), "{seen}");
    }
}

/// A mark left from the time the parts were built apart would hide a test for
/// ever: `cargo test` passes over it and says nothing that fails.
#[test]
fn no_test_of_this_program_is_ignored() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/e2e_dashboard_roles");
    let mut parts = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let part = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.lines().any(|l| l.trim() == "#[test]"),
            "{part} has no test"
        );
        // Without its spaces, so that an attribute over several lines is one
        // piece. The patterns are in two pieces: this file is read too.
        let flat: String = text.split_whitespace().collect();
        let on_a_condition = flat
            .split(concat!("#[", "cfg_attr("))
            .skip(1)
            .any(|rest| rest.split(']').next().unwrap().contains("ignore"));
        assert!(
            !flat.contains(concat!("#[", "ignore")) && !on_a_condition,
            "{part} has a test that is ignored"
        );
        parts += 1;
    }
    assert!(parts >= 7, "{parts}");
}

/// The helpers do what the scripts' tests take for granted.
#[test]
fn the_helpers_make_a_role_a_rule_and_an_old_sign_in() {
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    let owner = hub.person("pub-owner", "publisher");
    let plain = hub.person("pub-plain", "publisher");
    hub.add_space("sales", "pub-owner", Visibility::Private, None, "static", 1);
    role(
        &hub,
        "space",
        "log-reader",
        &["space.open", "space.logs.read"],
        json!({"description": "Reads the log."}),
    );
    role(
        &hub,
        "server",
        "account-manager",
        &["server.spaces.create", "server.users.read"],
        json!({"reach": "*"}),
    );
    let of = |path: &str, token: &str| {
        let answer = hub.api("GET", path, Some(token), None);
        assert_eq!(answer.status, 200, "{path}: {}", answer.text());
        answer.json()
    };
    let made = of("/api/v1/roles/space/log-reader", &hub.admin);
    assert_eq!(made["description"], "Reads the log.", "{made}");
    let made = of("/api/v1/roles/server/account-manager", &hub.admin);
    assert_eq!(made["reach"], "*", "{made}");

    rule(&hub, "sales", ("user", "pub-plain"), "viewer");
    rule(&hub, "sales", ("user", "pub-owner"), "viewer");
    // The second rule of one person takes the place of the first.
    rule(&hub, "sales", ("user", "pub-plain"), "log-reader");
    let access = of("/api/v1/spaces/sales/access", &owner.token);
    assert_eq!(access["rules"].as_array().unwrap().len(), 2, "{access}");
    let space = of("/api/v1/spaces/sales", &plain.token);
    assert_eq!(
        space["my_permissions"],
        json!(["space.logs.read", "space.open"]),
        "{space}"
    );

    let old = cookie_aged(&hub, "admin", 20);
    let other = cookie_aged(&hub, "pub-plain", 1);
    assert_ne!(old, other);
    for cookie in [&old, &other] {
        let page = hub.page(Some(cookie), "/auth/account");
        assert_eq!(page.status, 200, "{}", page.text());
    }
    let given = input(&hub, &[("admin", &old), ("pub-plain", &other)]);
    assert_eq!(given["cookies"]["admin"], json!(old), "{given}");
    assert_eq!(given["password"], plain_hub::PASSWORD, "{given}");
}
