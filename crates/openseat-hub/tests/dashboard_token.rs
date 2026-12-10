//! Dashboard piece D3a2: the dashboard's token. The exchange through the
//! Hub's pages and API, what the token may do (the table of the API), what
//! it may never do, and its end with the session (design `dashboard.md`,
//! §4; decisions DB-17 to DB-24).
//!
//! Host names are made up, under a reserved test domain: the Hub is
//! `localhost`, spaces are under `apps.test`, the dashboard is `dash.test`.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use common::Reply;
use openseat_auth::dashboard::challenge_of;
use openseat_hub::api::dashboard_table::{Rule, table};
use openseat_store::model::Session;
use openseat_store::repo::SessionRepo;
use openseat_types::id::SessionId;
use plain_hub::{PASSWORD, PlainHub};
use serde_json::json;

const ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.test\"\n";

fn dash_origin(hub: &PlainHub) -> String {
    format!("http://dash.test:{}", hub.port)
}

/// A secret as the dashboard makes it.
fn secret(n: u8) -> String {
    format!("{:0>43}", format!("secret-{n}"))
}

/// The Hub's step: the browser with `cookie` comes with the digest of
/// `secret`. Answers the redirect.
fn authorize(hub: &PlainHub, cookie: Option<&str>, secret: &str, state: &str) -> Reply {
    let path = format!(
        "/auth/dashboard?challenge={}&state={state}",
        challenge_of(secret)
    );
    hub.page(cookie, &path)
}

/// The code in the fragment of the address the Hub sends the browser to.
fn code_of(reply: &Reply) -> (String, String) {
    assert_eq!(reply.status, 302, "{}", reply.text());
    let at = reply.header("location").expect("a location").to_owned();
    let fragment = at.split_once("/#").expect("a fragment").1.to_owned();
    let get = |key: &str| {
        fragment
            .split('&')
            .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("no {key} in {at}"))
            .to_owned()
    };
    (get("code"), get("state"))
}

/// The dashboard's call for a token, as a browser sends it from the
/// dashboard's page: no cookie, and `same-site`.
fn exchange(hub: &PlainHub, code: &str, secret: &str) -> Reply {
    let origin = dash_origin(hub);
    let body = json!({ "code": code, "secret": secret }).to_string();
    common::http(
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
    )
}

/// A token for the browser with `cookie`, through the whole exchange.
fn token_of(hub: &PlainHub, cookie: &str) -> String {
    let s = secret(1);
    let (code, _) = code_of(&authorize(hub, Some(cookie), &s, "st"));
    let reply = exchange(hub, &code, &s);
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["token"].as_str().unwrap().to_owned()
}

/// A request of the dashboard's page, with its token.
fn call(hub: &PlainHub, method: &str, path: &str, token: &str) -> Reply {
    let origin = dash_origin(hub);
    let bearer = format!("Bearer {token}");
    let mut headers = vec![
        ("Authorization", bearer.as_str()),
        ("Origin", origin.as_str()),
        ("Sec-Fetch-Site", "same-site"),
    ];
    let body: Option<&[u8]> = match method {
        "GET" | "DELETE" => None,
        _ => {
            headers.push(("Content-Type", "application/json"));
            Some(b"{}")
        }
    };
    common::http(hub.port, method, &hub.host(), path, &headers, body)
}

fn error_code(reply: &Reply) -> String {
    reply.json()["code"].as_str().unwrap_or_default().to_owned()
}

/// A route's path with something in each variable segment.
fn concrete(template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let end = rest[start..].find('}').unwrap() + start;
        out.push_str(match &rest[start + 1..end] {
            "number" => "1",
            "id" => "0193a5b0-0000-7000-8000-000000000001",
            _ => "nothing-here",
        });
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

#[test]
fn the_hub_gives_a_code_to_a_signed_in_browser_and_sends_the_others_to_sign_in() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let s = secret(1);

    // No session: sign in first, and come back with the same challenge.
    let reply = authorize(&hub, None, &s, "abc");
    assert_eq!(reply.status, 302);
    let to = reply.header("location").unwrap();
    assert!(to.starts_with("/auth/signin?return="), "{to}");
    assert!(to.contains("auth%2Fdashboard"), "{to}");

    // A session: back to the dashboard, with the code in the fragment, and
    // no referrer carries it on.
    let reply = authorize(&hub, Some(&alice.cookie), &s, "abc");
    let to = reply.header("location").unwrap();
    assert!(
        to.starts_with(&format!("{}/#code=", dash_origin(&hub))),
        "{to}"
    );
    assert_eq!(reply.header("referrer-policy"), Some("no-referrer"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(code_of(&reply).1, "abc");

    // A challenge that is no digest, and a state that is no state.
    let bad = hub.page(
        Some(&alice.cookie),
        "/auth/dashboard?challenge=short&state=abc",
    );
    assert_eq!(bad.status, 400, "{}", bad.text());
    let bad = hub.page(
        Some(&alice.cookie),
        &format!("/auth/dashboard?challenge={}&state=a%3Cb", challenge_of(&s)),
    );
    assert_eq!(bad.status, 400);

    // Where the code goes is the configured address and nothing else: no
    // parameter names a place.
    let to = hub.page(
        Some(&alice.cookie),
        &format!(
            "/auth/dashboard?challenge={}&state=x&redirect=https%3A%2F%2Fevil.test&return=//evil.test",
            challenge_of(&s)
        ),
    );
    assert!(
        to.header("location")
            .unwrap()
            .starts_with(&dash_origin(&hub)),
        "{:?}",
        to.header("location")
    );
}

#[test]
fn with_the_dashboard_off_the_hub_has_no_exchange_page() {
    let hub = PlainHub::start("");
    let alice = hub.person("alice", "publisher");
    let reply = authorize(&hub, Some(&alice.cookie), &secret(1), "abc");
    assert_eq!(reply.status, 404, "{}", reply.text());
}

#[test]
fn the_dashboard_exchanges_its_code_and_secret_for_a_token_that_works_once_per_code() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let s = secret(1);
    let (code, _) = code_of(&authorize(&hub, Some(&alice.cookie), &s, "st"));

    // The wrong secret is refused, and the code is gone for the right one.
    let wrong = exchange(&hub, &code, &secret(2));
    assert_eq!(wrong.status, 403);
    assert_eq!(error_code(&wrong), "auth.forbidden");
    assert_eq!(exchange(&hub, &code, &s).status, 403);

    let (code, _) = code_of(&authorize(&hub, Some(&alice.cookie), &s, "st"));
    let reply = exchange(&hub, &code, &s);
    assert_eq!(reply.status, 200, "{}", reply.text());
    // The browser may read the answer: the dashboard's origin, no cookie.
    assert_eq!(
        reply.header("access-control-allow-origin"),
        Some(dash_origin(&hub).as_str())
    );
    assert!(reply.header("access-control-allow-credentials").is_none());
    let token = reply.json()["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("osd_"));
    assert_eq!(exchange(&hub, &code, &s).status, 403);

    // The token answers the API; the cookie does not come into it.
    let me = call(&hub, "GET", "/api/v1/users/me", &token);
    assert_eq!(me.status, 200, "{}", me.text());
    assert_eq!(me.json()["name"], "alice");
}

#[test]
fn the_guards_of_db_22_hold_on_the_exchange_and_the_renewal() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let s = secret(1);
    let (code, _) = code_of(&authorize(&hub, Some(&alice.cookie), &s, "st"));
    let body = json!({ "code": code, "secret": s }).to_string();
    // The exchange from a stranger's page is no more than a call without a
    // cookie that needs the secret: it works for whoever holds both, and
    // the cross-origin permission is the dashboard's alone.
    let other = format!("http://other.test:{}", hub.port);
    let reply = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/api/v1/auth/dashboard-token",
        &[
            ("Origin", &other),
            ("Sec-Fetch-Site", "cross-site"),
            ("Content-Type", "application/json"),
        ],
        Some(body.as_bytes()),
    );
    assert!(reply.header("access-control-allow-origin").is_none());
    let preflight = common::http(
        hub.port,
        "OPTIONS",
        &hub.host(),
        "/api/v1/auth/dashboard-token",
        &[
            ("Origin", &other),
            ("Access-Control-Request-Method", "POST"),
        ],
        None,
    );
    assert_eq!(preflight.status, 403);
    assert_eq!(error_code(&preflight), "auth.origin_refused");
    // The code was used by that call whatever its outcome.
    let _ = reply;
    assert_eq!(exchange(&hub, &code, &s).status, 403);

    // The Hub's session cookie on a call of the API is no credential: with
    // a cookie and no token the exchange's neighbours refuse.
    let me = common::http(
        hub.port,
        "GET",
        &hub.host(),
        "/api/v1/users/me",
        &[("Cookie", &alice.cookie), ("Origin", &dash_origin(&hub))],
        None,
    );
    assert_eq!(me.status, 401);
}

#[test]
fn the_table_decides_what_the_token_may_do() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let token = token_of(&hub, &alice.cookie);
    let mut asked = 0;
    for e in table() {
        let method = e.route.method.as_str();
        let path = concrete(e.route.path);
        if path == "/api/v1/auth/dashboard-token/renew" {
            // A renewal replaces the token; the renewal tests cover it.
            continue;
        }
        let reply = call(&hub, method, &path, &token);
        let code = error_code(&reply);
        match e.rule {
            Rule::Refuse => {
                assert_eq!(reply.status, 403, "{method} {path}: {}", reply.text());
                assert_eq!(code, "auth.review_required", "{method} {path}");
            }
            Rule::Open if path == "/api/v1/auth/password" => {
                // Open to the table, but the handler itself refuses a dashboard token.
                assert_eq!(code, "auth.review_required", "{method} {path}");
            }
            Rule::Read | Rule::Allow(_) | Rule::Open => {
                assert_ne!(code, "auth.review_required", "{method} {path}");
                assert_ne!(code, "auth.fresh_signin_required", "{method} {path}");
            }
            Rule::AdminRead => {
                // Alice is no administrator: her role refuses, not the
                // table's rule of freshness.
                assert_ne!(code, "auth.review_required", "{method} {path}");
                assert_ne!(code, "auth.fresh_signin_required", "{method} {path}");
                assert_eq!(reply.status, 403, "{method} {path}: {}", reply.text());
            }
        }
        asked += 1;
    }
    assert!(asked > 90, "{asked}");
    // A route that is not in the table is refused as the rest are.
    let reply = call(&hub, "POST", "/api/v1/nothing-here", &token);
    assert_eq!(reply.status, 404);
}

#[test]
fn what_the_token_may_never_do_is_refused_before_anything_changes() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let token = token_of(&hub, &alice.cookie);

    // It makes no other token.
    let made = call(&hub, "POST", "/api/v1/tokens", &token);
    assert_eq!(error_code(&made), "auth.review_required");
    let body = json!({ "label": "copy", "scopes": ["read"] }).to_string();
    let origin = dash_origin(&hub);
    let bearer = format!("Bearer {token}");
    let made = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/api/v1/tokens",
        &[
            ("Authorization", &bearer),
            ("Origin", &origin),
            ("Content-Type", "application/json"),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(
        (made.status, error_code(&made).as_str()),
        (403, "auth.review_required")
    );
    let tokens = hub.api("GET", "/api/v1/tokens", Some(&alice.token), None);
    let listed = tokens.json();
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["label"] != "copy"),
        "{listed}"
    );

    // It changes no password: not by the API, and not by the page.
    let body = json!({ "new_password": "another long password", "current_password": PASSWORD })
        .to_string();
    let changed = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/api/v1/auth/password",
        &[
            ("Authorization", &bearer),
            ("Content-Type", "application/json"),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(
        (changed.status, error_code(&changed).as_str()),
        (403, "auth.review_required")
    );
    let signed = hub.runtime.block_on(hub.app.auth.sign_in(
        "alice",
        PASSWORD,
        "127.0.0.1".parse().unwrap(),
    ));
    assert!(signed.is_ok(), "the password is the one it was");

    // It gives no change that needs a review or a fresh sign-in: of a
    // user, a group, a setting, a secret, access, an integration.
    for (method, path) in [
        ("POST", "/api/v1/users"),
        ("PUT", "/api/v1/groups/staff"),
        ("PUT", "/api/v1/spaces/nothing-here/secrets/key"),
        ("PUT", "/api/v1/spaces/nothing-here/access"),
        ("PATCH", "/api/v1/spaces/nothing-here"),
        ("POST", "/api/v1/integrations"),
    ] {
        let reply = call(&hub, method, path, &token);
        assert_eq!(
            (reply.status, error_code(&reply).as_str()),
            (403, "auth.review_required"),
            "{method} {path}: {}",
            reply.text()
        );
    }

    // The Hub's own extension routes do not take it either.
    let reply = common::http(
        hub.port,
        "GET",
        &hub.host(),
        "/__api__/v1/user",
        &[("Authorization", &format!("Key {token}"))],
        None,
    );
    assert!(
        reply.status == 401 || reply.status == 404,
        "{}",
        reply.status
    );
}

#[test]
fn an_administrator_s_reads_need_a_sign_in_by_proof_within_fifteen_minutes() {
    let hub = PlainHub::start(ON);
    let admin = hub.admin_person();
    // A session that signed in by proof just now.
    let token = token_of(&hub, &admin.cookie);
    for path in ["/api/v1/users", "/api/v1/groups", "/api/v1/admin/status"] {
        let reply = call(&hub, "GET", path, &token);
        assert_eq!(reply.status, 200, "{path}: {}", reply.text());
    }
    // An administrator who has a session from an ordinary sign-in through a
    // provider has no such proof: the reads are refused until the browser
    // goes to sign in again, and the other reads go on.
    let cookie = unproven_cookie(&hub, "admin");
    let token = token_of(&hub, &cookie);
    for path in ["/api/v1/users", "/api/v1/groups", "/api/v1/admin/status"] {
        let reply = call(&hub, "GET", path, &token);
        assert_eq!(reply.status, 403, "{path}: {}", reply.text());
        assert_eq!(error_code(&reply), "auth.fresh_signin_required", "{path}");
    }
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &token).status, 200);
    assert_eq!(call(&hub, "GET", "/api/v1/spaces", &token).status, 200);
    // And what an administrator's token may change is no more than anyone's.
    let reply = call(&hub, "POST", "/api/v1/users", &token);
    assert_eq!(error_code(&reply), "auth.review_required");
}

/// The cookie of a session of `name` that holds no proof of a sign-in: as
/// after an ordinary sign-in through a provider.
fn unproven_cookie(hub: &PlainHub, name: &str) -> String {
    use openseat_auth::session::CookieKind;
    use openseat_store::repo::UserRepo;
    let value = "u".repeat(43);
    hub.runtime.block_on(async {
        let user = hub.app.store.user_by_name(name).await.unwrap().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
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
fn a_renewal_replaces_the_token_and_the_use_of_the_old_one_ends_every_token_of_the_session() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let first = token_of(&hub, &alice.cookie);
    let origin = dash_origin(&hub);
    let renew = |token: &str| {
        common::http(
            hub.port,
            "POST",
            &hub.host(),
            "/api/v1/auth/dashboard-token/renew",
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("Origin", &origin),
                ("Sec-Fetch-Site", "same-site"),
            ],
            None,
        )
    };
    let renewed = renew(&first);
    assert_eq!(renewed.status, 200, "{}", renewed.text());
    let second = renewed.json()["token"].as_str().unwrap().to_owned();
    assert_ne!(first, second);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &second).status, 200);

    // A copy of the first: it is refused, and the successor goes with it.
    let old = call(&hub, "GET", "/api/v1/users/me", &first);
    assert_eq!(old.status, 401);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &second).status, 401);
    assert_eq!(renew(&first).status, 401);
    assert_eq!(renew(&second).status, 401);
    // The browser goes through the Hub again, without signing in again.
    let again = token_of(&hub, &alice.cookie);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &again).status, 200);
    // The event says so, once, and holds no token.
    let events = hub.runtime.block_on(async {
        use openseat_store::repo::EventRepo;
        hub.app.events.flush().await;
        hub.app.store.list_events(None, None, 500).await.unwrap()
    });
    let reused: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "dashboard.token_reused")
        .collect();
    assert_eq!(reused.len(), 1, "{reused:?}");
    let text = serde_json::to_string(&events).unwrap();
    assert!(!text.contains(&first) && !text.contains(&second), "{text}");
}

#[test]
fn the_token_ends_with_the_session_at_sign_out_and_with_the_others() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let own = hub.cookie_of("alice");
    let first = token_of(&hub, &own);
    let other = hub.cookie_of("alice");
    let second = token_of(&hub, &other);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &first).status, 200);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &second).status, 200);

    // "Sign out the others" from the browser that holds `own`.
    let origin = hub.origin();
    let done = common::http(
        hub.port,
        "POST",
        &hub.host(),
        openseat_hub::web::password::SIGN_OUT_OTHERS_ROUTE,
        &[
            ("Cookie", &own),
            ("Origin", &origin),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(b""),
    );
    assert!(
        done.status == 200 || done.status == 302 || done.status == 303,
        "{}",
        done.status
    );
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &second).status, 401);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &first).status, 200);

    // Signing out ends the token of the session.
    let out = common::http(
        hub.port,
        "POST",
        &hub.host(),
        openseat_hub::web::SIGNOUT_PATH,
        &[
            ("Cookie", &own),
            ("Origin", &origin),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(b""),
    );
    assert!(
        out.status == 200 || out.status == 302 || out.status == 303,
        "{}",
        out.status
    );
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &first).status, 401);
    let _ = alice;
}

#[test]
fn a_disabled_user_and_a_changed_password_end_the_token() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let bob = hub.person("bob", "publisher");
    let alice_token = token_of(&hub, &alice.cookie);
    let bob_token = token_of(&hub, &bob.cookie);
    assert_eq!(
        call(&hub, "GET", "/api/v1/users/me", &alice_token).status,
        200
    );

    // The administrator disables bob.
    let bob_id = "bob";
    let got = hub.api(
        "GET",
        &format!("/api/v1/users/{bob_id}"),
        Some(&hub.admin),
        None,
    );
    let revision = got.json()["revision"].as_i64().unwrap();
    let origin = hub.origin();
    let bearer = format!("Bearer {}", hub.admin);
    let if_match = revision.to_string();
    let changed = common::http(
        hub.port,
        "PATCH",
        &hub.host(),
        &format!("/api/v1/users/{bob_id}"),
        &[
            ("Authorization", &bearer),
            ("Origin", &origin),
            ("If-Match", &if_match),
            ("Content-Type", "application/json"),
        ],
        Some(br#"{"disabled":true}"#),
    );
    assert_eq!(changed.status, 200, "{}", changed.text());
    assert_eq!(
        call(&hub, "GET", "/api/v1/users/me", &bob_token).status,
        401
    );

    // Alice changes her password with her own token.
    let body = json!({ "new_password": "another long password", "current_password": PASSWORD })
        .to_string();
    let changed = hub.api(
        "POST",
        "/api/v1/auth/password",
        Some(&alice.token),
        Some(&body),
    );
    assert_eq!(changed.status, 204, "{}", changed.text());
    assert_eq!(
        call(&hub, "GET", "/api/v1/users/me", &alice_token).status,
        401
    );
}
