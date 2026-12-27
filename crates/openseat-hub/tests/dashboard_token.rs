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
use openseat_hub::api::route_table::{Dash, Need, READ_AS_ADMIN, Row, table};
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
    // The answer says how long the token lives, in seconds by the Hub's own
    // clock, and that agrees with `expires_at` to the second.
    let answer = reply.json();
    let left = answer["expires_in"].as_u64().expect("an expires_in");
    assert!((1..=3600).contains(&left), "{answer}");
    let ends: openseat_types::api::Timestamp =
        serde_json::from_value(answer["expires_at"].clone()).unwrap();
    let ends = ends.as_millis();
    let seconds_to_end = (ends - now_millis()) / 1000;
    assert!(
        (seconds_to_end - i64::try_from(left).unwrap()).abs() <= 5,
        "{answer} {seconds_to_end}"
    );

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
    assert_eq!(reply.status, 200, "{}", reply.text());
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
    // The code was used by that call.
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

/// A read that is an administrator's: its row needs a server permission.
fn admin_read(row: &Row) -> bool {
    row.dashboard == Dash::Read && matches!(row.need, Need::Server(_))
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
        match e.dashboard {
            Dash::Review => {
                assert_eq!(reply.status, 403, "{method} {path}: {}", reply.text());
                assert_eq!(code, "auth.review_required", "{method} {path}");
            }
            Dash::Open if path == "/api/v1/auth/password" => {
                // Open to the table, but the handler itself refuses a dashboard token.
                assert_eq!(code, "auth.review_required", "{method} {path}");
            }
            Dash::Read if !admin_read(e) => {
                assert_ne!(code, "auth.review_required", "{method} {path}");
                assert_ne!(code, "auth.fresh_signin_required", "{method} {path}");
            }
            Dash::Act | Dash::Open => {
                assert_ne!(code, "auth.review_required", "{method} {path}");
                assert_ne!(code, "auth.fresh_signin_required", "{method} {path}");
            }
            Dash::Read => {
                // Alice is no administrator: her role refuses, not the
                // table's rule of freshness.
                assert_ne!(code, "auth.review_required", "{method} {path}");
                assert_ne!(code, "auth.fresh_signin_required", "{method} {path}");
                assert_eq!(reply.status, 403, "{method} {path}: {}", reply.text());
            }
        }
        // The route is mounted: the Hub's answer for a path with nothing
        // behind it is another one (axum's router lists no routes, so the
        // walk asks each).
        assert!(
            !reply.text().contains("The Hub has nothing at this address"),
            "{method} {path} is in the table but nothing is mounted there"
        );
        asked += 1;
    }
    assert!(asked > 90, "{asked}");
    // The table has a row for each route the API names, and no other.
    let named: std::collections::BTreeSet<_> = openseat_types::api::ROUTES
        .iter()
        .map(|r| (r.method.as_str(), r.path))
        .collect();
    let listed: std::collections::BTreeSet<_> = table()
        .iter()
        .map(|e| (e.route.method.as_str(), e.route.path))
        .collect();
    assert_eq!(named, listed);
    // A path with nothing mounted is the Hub's own not-found, not a rule.
    let reply = call(&hub, "POST", "/api/v1/nothing-here", &token);
    assert_eq!(reply.status, 404);
    assert!(reply.text().contains("The Hub has nothing at this address"));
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
    session_cookie(hub, name, None)
}

/// The cookie of a session of `name` that signed in by proof at `proved`
/// (milliseconds), or never.
fn session_cookie(hub: &PlainHub, name: &str, proved: Option<i64>) -> String {
    use openseat_auth::session::CookieKind;
    use openseat_store::repo::UserRepo;
    // A value of its own for each session, so that several can stand side by
    // side in one Hub.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let value = format!("{:u>43}", format!("s{n}"));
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
            signed_in_at: proved,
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
fn a_renewal_makes_a_successor_and_the_old_token_goes_on_working_for_the_grace() {
    // DB-25 (1): within the thirty seconds after a renewal the replaced
    // token is accepted as before, so a copy in another tab or a request
    // in flight is not taken for a theft. A second renewal with it is
    // refused and ends every token (DB-27 (3)).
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
    // A renewal says its life in seconds as the exchange does.
    let left = renewed.json()["expires_in"]
        .as_u64()
        .expect("an expires_in");
    assert!((1..=3600).contains(&left), "{}", renewed.text());
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &second).status, 200);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &first).status, 200);
    // DB-27 (3): a second renewal of one token, even inside the grace, is
    // use of a replaced token: it is refused and ends every token of the
    // session, and the event is recorded once.
    assert_eq!(renew(&first).status, 401);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &second).status, 401);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &first).status, 401);
    assert_eq!(renew(&second).status, 401);
    let events = hub.runtime.block_on(async {
        use openseat_store::repo::EventRepo;
        hub.app.events.flush().await;
        hub.app.store.list_events(None, None, 500).await.unwrap()
    });
    let reused = events
        .iter()
        .filter(|e| e.kind == "dashboard.token_reused")
        .count();
    assert_eq!(reused, 1, "{events:?}");
    let text = serde_json::to_string(&events).unwrap();
    assert!(!text.contains(&first) && !text.contains(&second), "{text}");
}

#[test]
fn with_the_dashboard_off_nothing_exchanges_or_renews() {
    // DB-25 (4).
    let hub = PlainHub::start("");
    let alice = hub.person("alice", "publisher");
    let reply = exchange(&hub, "code", &secret(1));
    assert_eq!(reply.status, 404, "{}", reply.text());
    let renew = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/api/v1/auth/dashboard-token/renew",
        &[
            ("Authorization", "Bearer osd_nothing"),
            ("Sec-Fetch-Site", "same-site"),
        ],
        None,
    );
    assert_eq!(renew.status, 404, "{}", renew.text());
    let _ = alice;
}

#[test]
fn the_exchange_is_exempt_from_the_origin_rule_only_without_a_cookie() {
    // DB-25 (7).
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let s = secret(1);
    let (code, _) = code_of(&authorize(&hub, Some(&alice.cookie), &s, "st"));
    let body = json!({ "code": code, "secret": s }).to_string();
    let other = format!("http://other.test:{}", hub.port);
    let with_cookie = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/api/v1/auth/dashboard-token",
        &[
            ("Origin", &other),
            ("Sec-Fetch-Site", "cross-site"),
            ("Cookie", &alice.cookie),
            ("Content-Type", "application/json"),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(with_cookie.status, 403, "{}", with_cookie.text());
    assert_eq!(error_code(&with_cookie), "auth.origin_refused");
}

#[test]
fn a_session_keeps_ten_unused_codes_and_the_oldest_goes() {
    // DB-25 (6).
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let s = secret(1);
    let codes: Vec<String> = (0..11)
        .map(|_| code_of(&authorize(&hub, Some(&alice.cookie), &s, "st")).0)
        .collect();
    assert_eq!(exchange(&hub, &codes[0], &s).status, 403);
    assert_eq!(exchange(&hub, &codes[10], &s).status, 200);
    assert_eq!(exchange(&hub, &codes[1], &s).status, 200);
}

#[test]
fn an_administrator_with_no_fresh_sign_in_reaches_no_space_by_the_role_alone() {
    // DB-25 (3).
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    hub.person("alice", "publisher");
    hub.add_space("alice-private", "alice", Visibility::Private, None, "", 1);
    let admin_cookie = unproven_cookie(&hub, "admin");
    let stale = token_of(&hub, &admin_cookie);
    let fresh = token_of(&hub, &hub.admin_person().cookie);
    let path = "/api/v1/spaces/alice-private";
    let reply = call(&hub, "GET", path, &stale);
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(error_code(&reply), "auth.fresh_signin_required");
    let listed = call(&hub, "GET", "/api/v1/spaces", &stale);
    assert_eq!(listed.status, 200);
    assert!(
        !listed.text().contains("alice-private"),
        "{}",
        listed.text()
    );
    assert_eq!(call(&hub, "GET", path, &fresh).status, 200);
    let listed = call(&hub, "GET", "/api/v1/spaces", &fresh);
    assert!(listed.text().contains("alice-private"), "{}", listed.text());
}

#[test]
fn a_followed_stream_goes_on_across_a_renewal() {
    // DB-25 (1): a stream opened with a token is not ended when the
    // dashboard renews it, and nothing is taken for a theft.
    use openseat_types::project::Visibility;
    use std::io::{Read, Write};
    let hub = PlainHub::start(&format!("{ON}\n[access]\ncache_ttl = \"1s\"\n"));
    let alice = hub.person("alice", "publisher");
    hub.add_space("alice-app", "alice", Visibility::Private, None, "", 1);
    let first = token_of(&hub, &alice.cookie);
    let user = hub
        .runtime
        .block_on(async {
            use openseat_store::repo::UserRepo;
            hub.app.store.user_by_name("alice").await.unwrap().unwrap()
        })
        .id;
    let mut stream = std::net::TcpStream::connect(("localhost", hub.port)).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_millis(300)))
        .unwrap();
    let request = format!(
        "GET /api/v1/spaces/alice-app/events?follow=true HTTP/1.1\r\nHost: {}\r\n\
         Authorization: Bearer {first}\r\nOrigin: {}\r\nSec-Fetch-Site: same-site\r\n\r\n",
        hub.host(),
        dash_origin(&hub)
    );
    stream.write_all(request.as_bytes()).unwrap();
    let wait_for = |want: usize| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while hub.app.follows.count(user) != want {
            assert!(std::time::Instant::now() < deadline, "follows != {want}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    wait_for(1);
    let renewed = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/api/v1/auth/dashboard-token/renew",
        &[
            ("Authorization", &format!("Bearer {first}")),
            ("Origin", &dash_origin(&hub)),
            ("Sec-Fetch-Site", "same-site"),
        ],
        None,
    );
    assert_eq!(renewed.status, 200, "{}", renewed.text());
    // Several rechecks pass (the interval is a second): the stream stays.
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert_eq!(hub.app.follows.count(user), 1);
    let mut buffer = [0u8; 1024];
    assert!(
        !matches!(stream.read(&mut buffer), Ok(0)),
        "the stream was closed"
    );
    let events = hub.runtime.block_on(async {
        use openseat_store::repo::EventRepo;
        hub.app.events.flush().await;
        hub.app.store.list_events(None, None, 500).await.unwrap()
    });
    assert!(events.iter().all(|e| e.kind != "dashboard.token_reused"));
    drop(stream);
    wait_for(0);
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

/// A stream of the events of a space, opened with `token`.
fn open_stream(hub: &PlainHub, token: &str, space: &str) -> std::net::TcpStream {
    use std::io::Write;
    let mut stream = std::net::TcpStream::connect(("localhost", hub.port)).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_millis(300)))
        .unwrap();
    let request = format!(
        "GET /api/v1/spaces/{space}/events?follow=true HTTP/1.1\r\nHost: {}\r\n\
         Authorization: Bearer {token}\r\nOrigin: {}\r\nSec-Fetch-Site: same-site\r\n\r\n",
        hub.host(),
        dash_origin(hub)
    );
    stream.write_all(request.as_bytes()).unwrap();
    stream
}

fn user_id(hub: &PlainHub, name: &str) -> openseat_types::id::UserId {
    hub.runtime.block_on(async {
        use openseat_store::repo::UserRepo;
        hub.app.store.user_by_name(name).await.unwrap().unwrap().id
    })
}

fn wait_for_follows(hub: &PlainHub, user: openseat_types::id::UserId, want: usize, secs: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while hub.app.follows.count(user) != want {
        assert!(
            std::time::Instant::now() < deadline,
            "the follows are not {want}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[test]
fn the_sweep_leaves_the_token_of_a_live_session_and_its_stream_goes_on() {
    // DB-27 (1): the sweep deleted the row of an expired dashboard token,
    // and the stream, which checks again with it, ended ten minutes after
    // it was opened, though the session lived.
    use openseat_types::project::Visibility;
    use std::io::Read;
    let hub = PlainHub::start(&format!("{ON}\n[access]\ncache_ttl = \"1s\"\n"));
    let alice = hub.person("alice", "publisher");
    hub.add_space("alice-app", "alice", Visibility::Private, None, "", 1);
    let token = token_of(&hub, &alice.cookie);
    let user = user_id(&hub, "alice");
    let mut stream = open_stream(&hub, &token, "alice-app");
    wait_for_follows(&hub, user, 1, 10);
    // The sweep, as it is hours later: the token is long expired.
    let later = hub.app.now() + 2 * 3_600_000;
    let hash = openseat_secrets::token_hash(&token);
    hub.runtime.block_on(async {
        use openseat_store::repo::{DashboardRepo, TokenRepo};
        hub.app.store.delete_expired_tokens(later).await.unwrap();
        hub.app.store.delete_expired_dashboard(later).await.unwrap();
        assert!(
            hub.app.store.token_by_hash(&hash).await.unwrap().is_some(),
            "the sweep deleted the token of a live session"
        );
    });
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert_eq!(hub.app.follows.count(user), 1);
    let mut buffer = [0u8; 1024];
    assert!(
        !matches!(stream.read(&mut buffer), Ok(0)),
        "the stream was closed"
    );
    // The token itself is no pass any more (it expired), and ends nothing.
    drop(stream);
    wait_for_follows(&hub, user, 0, 10);
}

#[test]
fn two_renewals_at_once_end_every_token_and_are_recorded_once() {
    // DB-27 (3), over HTTP.
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let first = token_of(&hub, &alice.cookie);
    let origin = dash_origin(&hub);
    let renew = || {
        common::http(
            hub.port,
            "POST",
            &hub.host(),
            "/api/v1/auth/dashboard-token/renew",
            &[
                ("Authorization", &format!("Bearer {first}")),
                ("Origin", &origin),
                ("Sec-Fetch-Site", "same-site"),
            ],
            None,
        )
    };
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(renew);
        let b = scope.spawn(renew);
        (a.join().unwrap(), b.join().unwrap())
    });
    let mut statuses = [a.status, b.status];
    statuses.sort_unstable();
    // Whichever came second, it was use of a replaced token.
    assert_eq!(statuses, [200, 401], "{} / {}", a.text(), b.text());
    let winner = if a.status == 200 { &a } else { &b };
    let successor = winner.json()["token"].as_str().unwrap().to_owned();
    assert_eq!(
        call(&hub, "GET", "/api/v1/users/me", &successor).status,
        401
    );
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &first).status, 401);
    let events = hub.runtime.block_on(async {
        use openseat_store::repo::EventRepo;
        hub.app.events.flush().await;
        hub.app.store.list_events(None, None, 500).await.unwrap()
    });
    let reused = events
        .iter()
        .filter(|e| e.kind == "dashboard.token_reused")
        .count();
    assert_eq!(reused, 1, "{events:?}");
    // Another tab makes its own token by its own exchange.
    let other = hub.cookie_of("alice");
    let own = token_of(&hub, &other);
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &own).status, 200);
}

#[test]
fn with_the_dashboard_off_a_token_that_was_made_is_no_pass_and_no_stream_goes_on() {
    // DB-27 (4) of the order: a Hub with the dashboard off, and a token and
    // a session that came from before. The token is refused for a request
    // and for the check of a stream alike.
    use openseat_auth::dashboard::DashboardAuthorized;
    let hub = PlainHub::start("");
    hub.person("alice", "publisher");
    let (cookie, _) = hub.sign_in_of("alice");
    let value = cookie.split_once('=').unwrap().1.to_owned();
    let s = secret(1);
    let token = hub.runtime.block_on(async {
        let code = match hub
            .app
            .auth
            .authorize_dashboard(Some(&value), &challenge_of(&s))
            .await
            .unwrap()
        {
            DashboardAuthorized::Code(code) => code,
            other => panic!("no code: {other:?}"),
        };
        hub.app
            .auth
            .exchange_dashboard_code(&code, &s)
            .await
            .unwrap()
            .value
    });
    let reply = call(&hub, "GET", "/api/v1/users/me", &token);
    assert_eq!(reply.status, 401, "{}", reply.text());
    let again = openseat_hub::api::Again::for_token(&token);
    let rechecked = hub.runtime.block_on(again.run(&hub.app));
    assert!(rechecked.is_err(), "a stream of a dashboard token went on");
}

#[test]
fn an_administrator_with_no_fresh_sign_in_reaches_no_run_deployment_or_change_by_the_role_alone() {
    // The rule of DB-25 (3) holds on the routes keyed by an id too.
    use openseat_store::conformance::{bundle, change, deployment, runs, version};
    use openseat_store::model::ChangeKind;
    use openseat_store::repo::{DeploymentRepo, RunRepo, SpaceRepo, UserRepo};
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    hub.person("alice", "publisher");
    let id = hub.add_space("alice-private", "alice", Visibility::Private, None, "", 1);
    let (deployment_id, run_id, change_id) = hub.runtime.block_on(async {
        let space = hub.app.store.space(id).await.unwrap().unwrap();
        let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
        let bundle = bundle(&space, &"a".repeat(64));
        hub.app.store.insert_bundle(&bundle).await.unwrap();
        let made = version(&bundle);
        hub.app.store.insert_version(&made).await.unwrap();
        let deployment = deployment(&bundle, &owner);
        hub.app.store.lock_space(&deployment).await.unwrap();
        let run = runs::run(&made, &owner);
        hub.app.store.insert_run(&run).await.unwrap();
        let change = change(&space, &owner, ChangeKind::Settings);
        hub.app.store.insert_change(&change).await.unwrap();
        (deployment.id, run.id, change.id)
    });
    let stale = token_of(&hub, &unproven_cookie(&hub, "admin"));
    let fresh = token_of(&hub, &hub.admin_person().cookie);
    for path in [
        format!("/api/v1/deployments/{deployment_id}"),
        format!("/api/v1/runs/{run_id}"),
        format!("/api/v1/changes/{change_id}"),
    ] {
        let reply = call(&hub, "GET", &path, &stale);
        assert_eq!(reply.status, 403, "{path}: {}", reply.text());
        assert_eq!(error_code(&reply), "auth.fresh_signin_required", "{path}");
        let reply = call(&hub, "GET", &path, &fresh);
        assert_eq!(reply.status, 200, "{path}: {}", reply.text());
    }
}

#[test]
fn a_stream_of_an_administrator_ends_when_fifteen_minutes_have_passed_since_the_proof() {
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(&format!("{ON}\n[access]\ncache_ttl = \"1s\"\n"));
    hub.person("alice", "publisher");
    hub.add_space("alice-private", "alice", Visibility::Private, None, "", 1);
    // The administrator proved a sign-in a little less than fifteen
    // minutes ago: the stream opens, and ends at a recheck soon after.
    let cookie = session_cookie(&hub, "admin", Some(now_millis() - 15 * 60_000 + 5_000));
    let token = token_of(&hub, &cookie);
    let admin = user_id(&hub, "admin");
    let _stream = open_stream(&hub, &token, "alice-private");
    wait_for_follows(&hub, admin, 1, 10);
    wait_for_follows(&hub, admin, 0, 20);
}

/// DB-35: every read of the table asks the read scope, which is all the
/// dashboard's token has for a read; and the person's role is still checked.
#[test]
fn every_read_of_the_table_asks_only_the_read_scope_and_still_checks_the_role() {
    use openseat_store::model::SpaceRole;
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let bob = hub.person("bob", "publisher");
    let id = hub.add_space(
        "report",
        "alice",
        Visibility::Private,
        None,
        "static",
        plain_hub::T0 + 1,
    );
    hub.grant_user(id, "bob", SpaceRole::Viewer);
    let mine = token_of(&hub, &alice.cookie);
    let theirs = token_of(&hub, &bob.cookie);
    let mut asked = 0;
    for e in table().iter().filter(|e| {
        e.dashboard == Dash::Read && !admin_read(e) && !READ_AS_ADMIN.contains(&e.route)
    }) {
        let path = concrete(&e.route.path.replace("{name}", "report"));
        let reply = call(&hub, e.route.method.as_str(), &path, &mine);
        // The scope is no reason to refuse the owner of a space: what is
        // refused is another thing (a missing id, a role the route needs).
        assert!(
            !reply.text().contains("scope does not cover"),
            "GET {path} asks a scope the dashboard's token has not: {}",
            reply.text()
        );
        asked += 1;
    }
    assert!(asked > 25, "{asked}");
    // The role is still checked: a viewer is refused the owner's reads, by the
    // role and not by the scope.
    for path in [
        "/api/v1/spaces/report/addresses",
        "/api/v1/spaces/report/access",
    ] {
        let owner = call(&hub, "GET", path, &mine);
        assert_eq!(owner.status, 200, "{path}: {}", owner.text());
        let viewer = call(&hub, "GET", path, &theirs);
        assert_eq!(viewer.status, 403, "{path}: {}", viewer.text());
        assert!(!viewer.text().contains("scope does not cover"), "{path}");
    }
}

/// DB-36: a viewer of a space reads its runs and their logs, followed too,
/// and sees no values; starting and cancelling stay with collaborators.
#[test]
fn a_viewer_reads_the_runs_and_the_logs_of_a_space_without_their_values() {
    use openseat_store::conformance::{bundle, runs, version};
    use openseat_store::model::SpaceRole;
    use openseat_store::repo::{DeploymentRepo, RunRepo, SpaceRepo, UserRepo};
    use openseat_types::api::runs::RunState;
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let bob = hub.person("bob", "publisher");
    let carol = hub.person("carol", "publisher");
    let dave = hub.person("dave", "publisher");
    let id = hub.add_space(
        "nightly",
        "alice",
        Visibility::Private,
        None,
        "script-bash",
        plain_hub::T0 + 1,
    );
    hub.grant_user(id, "bob", SpaceRole::Viewer);
    hub.grant_user(id, "carol", SpaceRole::Collaborator);
    let run_id = hub.runtime.block_on(async {
        let space = hub.app.store.space(id).await.unwrap().unwrap();
        let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
        let bundle = bundle(&space, &"a".repeat(64));
        hub.app.store.insert_bundle(&bundle).await.unwrap();
        let made = version(&bundle);
        hub.app.store.insert_version(&made).await.unwrap();
        let mut run = runs::run(&made, &owner);
        run.state = RunState::Succeeded;
        run.exit_code = Some(0);
        run.started_at = Some(plain_hub::T0 + 2);
        run.finished_at = Some(plain_hub::T0 + 3);
        run.params = Some(
            serde_json::json!({"key": "private-value"})
                .as_object()
                .unwrap()
                .clone(),
        );
        hub.app.store.insert_run(&run).await.unwrap();
        let log = openseat_exec::runs::run_log(&hub.app.layout, run.id);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "the first line\nthe last line\n").unwrap();
        run.id
    });
    let (alice, bob, carol, dave) = (
        token_of(&hub, &alice.cookie),
        token_of(&hub, &bob.cookie),
        token_of(&hub, &carol.cookie),
        token_of(&hub, &dave.cookie),
    );
    let list = "/api/v1/spaces/nightly/runs";
    let one = format!("/api/v1/runs/{run_id}");
    let log = format!("/api/v1/runs/{run_id}/log");
    let followed = format!("{log}?follow=true");
    // Collaborators and the owner see the values; a viewer sees the run
    // without them, in the list and alone.
    for token in [&alice, &carol] {
        let reply = call(&hub, "GET", list, token);
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(reply.json()["items"][0]["params"]["key"], "private-value");
        let reply = call(&hub, "GET", &one, token);
        assert_eq!(reply.json()["params"]["key"], "private-value");
    }
    let reply = call(&hub, "GET", list, &bob);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["items"].as_array().unwrap().len(), 1);
    assert_eq!(reply.json()["items"][0]["state"], "succeeded");
    assert!(reply.json()["items"][0]["params"].is_null());
    assert!(!reply.text().contains("private-value"), "{}", reply.text());
    let reply = call(&hub, "GET", &one, &bob);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["state"], "succeeded");
    assert!(reply.json()["params"].is_null());
    assert!(!reply.text().contains("private-value"), "{}", reply.text());
    // The log, as it is and followed.
    for path in [&log, &followed] {
        let reply = call(&hub, "GET", path, &bob);
        assert_eq!(reply.status, 200, "{path}: {}", reply.text());
        let text = reply.text();
        assert!(text.contains("the first line"), "{path}: {text}");
        assert!(text.contains("the last line"), "{path}: {text}");
        assert!(text.contains("succeeded"), "{path}: {text}");
    }
    // A viewer starts and cancels nothing.
    for (method, path) in [("POST", list.to_owned()), ("POST", format!("{one}/cancel"))] {
        let reply = call(&hub, method, &path, &bob);
        assert_eq!(reply.status, 403, "{path}: {}", reply.text());
        assert_eq!(error_code(&reply), "auth.forbidden", "{path}");
    }
    // Who may not open the space does not find it.
    for path in [list, one.as_str(), log.as_str(), followed.as_str()] {
        let reply = call(&hub, "GET", path, &dave);
        assert_eq!(reply.status, 404, "{path}: {}", reply.text());
    }
}

type RunPlan = Box<dyn FnOnce(&mut openseat_store::model::Run)>;

/// Puts a version and runs into a space, straight into the store: `plan`
/// says what each run is like.
fn seed_runs(
    hub: &PlainHub,
    space: openseat_types::id::SpaceId,
    plans: Vec<RunPlan>,
) -> Vec<openseat_types::id::RunId> {
    use openseat_store::conformance::{bundle, runs, version};
    use openseat_store::repo::{DeploymentRepo, RunRepo, SpaceRepo, UserRepo};
    hub.runtime.block_on(async {
        let space = hub.app.store.space(space).await.unwrap().unwrap();
        let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
        let bundle = bundle(&space, &"d".repeat(64));
        hub.app.store.insert_bundle(&bundle).await.unwrap();
        let made = version(&bundle);
        hub.app.store.insert_version(&made).await.unwrap();
        let mut ids = Vec::new();
        for plan in plans {
            let mut run = runs::run(&made, &owner);
            plan(&mut run);
            hub.app.store.insert_run(&run).await.unwrap();
            ids.push(run.id);
        }
        ids
    })
}

/// DB-36 and its review: a viewer, and an administrator's token with no fresh
/// sign-in, read a run without its values and without the words about the
/// backend, and never the runs of a deployment; a collaborator and a fresh
/// administrator read all of it.
#[test]
fn a_viewer_and_a_stale_administrator_read_a_run_without_its_values_its_backend_and_deployments() {
    use openseat_store::model::SpaceRole;
    use openseat_types::api::runs::{RunState, RunTrigger};
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let bob = hub.person("bob", "publisher");
    let id = hub.add_space(
        "open",
        "alice",
        Visibility::AllUsers,
        None,
        "script-bash",
        plain_hub::T0 + 1,
    );
    hub.grant_user(id, "bob", SpaceRole::Viewer);
    let ended = |run: &mut openseat_store::model::Run| {
        run.state = RunState::Failed;
        run.finished_at = Some(plain_hub::T0 + 3);
        run.params = Some(
            serde_json::json!({"key": "private-value"})
                .as_object()
                .unwrap()
                .clone(),
        );
    };
    let ids = seed_runs(
        &hub,
        id,
        vec![
            Box::new(move |run| {
                ended(run);
                run.reason = Some(openseat_types::ErrorCode::BackendRuntimeRefused);
                run.message = Some("the backend docker-7 on node-2 refuses".to_owned());
            }),
            Box::new(move |run| {
                ended(run);
                run.reason = Some(openseat_types::ErrorCode::RunTimedOut);
                run.message = Some("the run ran longer than its limit".to_owned());
            }),
            Box::new(|run| {
                run.state = RunState::Succeeded;
                run.trigger = RunTrigger::Deploy;
            }),
        ],
    );
    let (backend_run, timeout_run, deploy_run) = (ids[0], ids[1], ids[2]);
    let stale = token_of(&hub, &unproven_cookie(&hub, "admin"));
    let fresh = token_of(&hub, &hub.admin_person().cookie);
    let viewer = token_of(&hub, &bob.cookie);
    let owner = token_of(&hub, &alice.cookie);
    let list = "/api/v1/spaces/open/runs";
    for (who, token) in [("viewer", &viewer), ("stale administrator", &stale)] {
        // The list has no run of a deployment; no value; no backend.
        let reply = call(&hub, "GET", list, token);
        assert_eq!(reply.status, 200, "{who}: {}", reply.text());
        let items = reply.json()["items"].as_array().unwrap().clone();
        assert_eq!(items.len(), 2, "{who}: {}", reply.text());
        assert!(!reply.text().contains("private-value"), "{who}");
        assert!(
            !reply.text().contains("docker-7"),
            "{who}: {}",
            reply.text()
        );
        assert!(!reply.text().contains("node-2"), "{who}");
        assert!(reply.text().contains("longer than its limit"), "{who}");
        let one = call(&hub, "GET", &format!("/api/v1/runs/{backend_run}"), token);
        assert_eq!(one.status, 200, "{who}: {}", one.text());
        assert!(one.json()["params"].is_null(), "{who}");
        assert_eq!(one.json()["reason"], "backend.runtime_refused", "{who}");
        assert!(!one.text().contains("docker-7"), "{who}: {}", one.text());
        // A run of a deployment is not found.
        for path in [
            format!("/api/v1/runs/{deploy_run}"),
            format!("/api/v1/runs/{deploy_run}/log"),
            format!("/api/v1/runs/{deploy_run}/log?follow=true"),
        ] {
            let reply = call(&hub, "GET", &path, token);
            assert_eq!(reply.status, 404, "{who} {path}: {}", reply.text());
        }
        // The end of a log, in the words a viewer may have.
        let log = call(
            &hub,
            "GET",
            &format!("/api/v1/runs/{backend_run}/log"),
            token,
        );
        assert_eq!(log.status, 200, "{who}");
        assert!(!log.text().contains("docker-7"), "{who}: {}", log.text());
        let log = call(
            &hub,
            "GET",
            &format!("/api/v1/runs/{timeout_run}/log"),
            token,
        );
        assert!(log.text().contains("longer than its limit"), "{who}");
    }
    for (who, token) in [("owner", &owner), ("fresh administrator", &fresh)] {
        let reply = call(&hub, "GET", list, token);
        assert_eq!(reply.json()["items"].as_array().unwrap().len(), 3, "{who}");
        let one = call(&hub, "GET", &format!("/api/v1/runs/{backend_run}"), token);
        assert_eq!(one.json()["params"]["key"], "private-value", "{who}");
        assert!(one.text().contains("docker-7"), "{who}: {}", one.text());
        let reply = call(&hub, "GET", &format!("/api/v1/runs/{deploy_run}"), token);
        assert_eq!(reply.status, 200, "{who}: {}", reply.text());
    }
    // The space's own answer: no node for a stale administrator or a viewer.
    for token in [&stale, &viewer] {
        let reply = call(&hub, "GET", "/api/v1/spaces/open", token);
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert!(reply.json()["nodes"].is_null(), "{}", reply.text());
    }
}

/// A viewer follows the log of a run that goes on past the access recheck,
/// and the stream ends once the viewer has no access to the space.
#[test]
fn a_viewer_follows_a_running_log_past_the_recheck_and_the_stream_ends_with_the_access() {
    use openseat_store::model::SpaceRole;
    use openseat_store::repo::{AccessRepo, SpaceRepo, UserRepo};
    use openseat_types::api::runs::RunState;
    use openseat_types::project::Visibility;
    use std::io::{Read, Write};
    let hub = PlainHub::start(&format!("{ON}\n[access]\ncache_ttl = \"1s\"\n"));
    hub.person("alice", "publisher");
    let bob = hub.person("bob", "publisher");
    let id = hub.add_space(
        "going",
        "alice",
        Visibility::Private,
        None,
        "script-bash",
        plain_hub::T0 + 1,
    );
    hub.grant_user(id, "bob", SpaceRole::Viewer);
    let ids = seed_runs(
        &hub,
        id,
        vec![Box::new(|run| {
            run.state = RunState::Running;
            run.started_at = Some(plain_hub::T0 + 2);
        })],
    );
    hub.runtime.block_on(async {
        let log = openseat_exec::runs::run_log(&hub.app.layout, ids[0]);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "still going\n").unwrap();
    });
    let token = token_of(&hub, &bob.cookie);
    let user = user_id(&hub, "bob");
    let mut stream = std::net::TcpStream::connect(("localhost", hub.port)).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_millis(300)))
        .unwrap();
    let request = format!(
        "GET /api/v1/runs/{}/log?follow=true HTTP/1.1\r\nHost: {}\r\n\
         Authorization: Bearer {token}\r\nOrigin: {}\r\nSec-Fetch-Site: same-site\r\n\r\n",
        ids[0],
        hub.host(),
        dash_origin(&hub)
    );
    stream.write_all(request.as_bytes()).unwrap();
    wait_for_follows(&hub, user, 1, 10);
    // Several rechecks pass (the interval is a second): the viewer's stream
    // stays, and has the line.
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert_eq!(hub.app.follows.count(user), 1);
    let mut got = Vec::new();
    let mut buffer = [0u8; 4096];
    while let Ok(n) = stream.read(&mut buffer) {
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buffer[..n]);
    }
    assert!(String::from_utf8_lossy(&got).contains("still going"));
    // The space is made private to them: the stream ends.
    hub.runtime.block_on(async {
        let space = hub.app.store.space(id).await.unwrap().unwrap();
        let bob = hub.app.store.user_by_name("bob").await.unwrap().unwrap();
        hub.app
            .store
            .delete_access_rule(space.id, openseat_store::model::Principal::User(bob.id))
            .await
            .unwrap();
    });
    wait_for_follows(&hub, user, 0, 20);
}

#[test]
fn a_token_of_the_read_scope_lists_the_addresses_of_its_owner_and_no_other_person_s() {
    use openseat_store::model::SpaceRole;
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let bob = hub.person("bob", "publisher");
    let id = hub.add_space(
        "report",
        "alice",
        Visibility::Private,
        None,
        "static",
        plain_hub::T0 + 1,
    );
    hub.grant_user(id, "bob", SpaceRole::Collaborator);
    let read = |who: &plain_hub::Person| {
        let made = hub.api(
            "POST",
            "/api/v1/tokens",
            Some(&who.token),
            Some(r#"{"label":"r","scopes":["read"]}"#),
        );
        assert_eq!(made.status, 201, "{}", made.text());
        made.json()["value"].as_str().unwrap().to_owned()
    };
    let (a, b) = (read(&alice), read(&bob));
    let listed = hub.api("GET", "/api/v1/spaces/report/addresses", Some(&a), None);
    assert_eq!(listed.status, 200, "{}", listed.text());
    assert_eq!(listed.json()[0]["value"], "report");
    let refused = hub.api("GET", "/api/v1/spaces/report/addresses", Some(&b), None);
    assert_eq!(refused.status, 403, "{}", refused.text());
    // Adding one still asks the deploy scope.
    let added = hub.api(
        "POST",
        "/api/v1/spaces/report/addresses",
        Some(&a),
        Some(r#"{"value":"report-two"}"#),
    );
    assert_eq!(added.status, 403, "{}", added.text());
}

// ---- D4a: the administrator's fresh sign-in ---------------------------------

const MINUTE_MS: i64 = 60_000;

/// What a browser sends to a page of the Hub with a form: its cookie and the
/// Hub's own origin.
fn post_form(hub: &PlainHub, cookie: &str, path: &str, body: &str) -> Reply {
    let origin = hub.origin();
    common::http(
        hub.port,
        "POST",
        &hub.host(),
        path,
        &[
            ("Cookie", cookie),
            ("Origin", &origin),
            ("Sec-Fetch-Site", "same-origin"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(body.as_bytes()),
    )
}

fn fresh_path(secret: &str, state: &str) -> String {
    format!(
        "/auth/dashboard/fresh?challenge={}&state={state}",
        challenge_of(secret)
    )
}

fn fresh_body(secret: &str, state: &str, password: &str) -> String {
    format!(
        "challenge={}&state={state}&password={}",
        challenge_of(secret),
        openseat_types::api::encode_segment(password)
    )
}

/// The reads an administrator's token is refused without a fresh sign-in:
/// every route the table lists as an administrator's read that has no
/// further need of an object.
const ADMIN_READS: [&str; 9] = [
    "/api/v1/events",
    "/api/v1/users",
    "/api/v1/users/admin",
    "/api/v1/groups",
    "/api/v1/users/admin/identities",
    "/api/v1/admin/status",
    "/api/v1/admin/backends",
    "/api/v1/admin/nodes",
    "/api/v1/admin/images",
];

#[test]
fn an_administrator_s_read_is_answered_until_fifteen_minutes_and_refused_after() {
    let hub = PlainHub::start(ON);
    hub.group("staff", &[]);
    let now = now_millis();
    for (age, answered) in [
        (0, true),
        (14 * MINUTE_MS, true),
        (16 * MINUTE_MS, false),
        (3 * 60 * MINUTE_MS, false),
    ] {
        let cookie = session_cookie(&hub, "admin", Some(now - age));
        let token = token_of(&hub, &cookie);
        for path in ADMIN_READS.iter().chain(&["/api/v1/groups/staff"]) {
            let reply = call(&hub, "GET", path, &token);
            if answered {
                assert_eq!(reply.status, 200, "{age} ms old, {path}: {}", reply.text());
            } else {
                assert_eq!(reply.status, 403, "{age} ms old, {path}: {}", reply.text());
                assert_eq!(error_code(&reply), "auth.fresh_signin_required", "{path}");
            }
        }
    }
}

#[test]
fn what_is_not_an_administrator_is_refused_these_reads_by_the_role_and_not_the_sign_in() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.group("staff", &[]);
    // Her sign-in is as fresh as can be; her role is no administrator's.
    let token = token_of(&hub, &alice.cookie);
    for path in ADMIN_READS.iter().chain(&["/api/v1/groups/staff"]) {
        let reply = call(&hub, "GET", path, &token);
        assert_eq!(reply.status, 403, "{path}: {}", reply.text());
        assert_eq!(error_code(&reply), "auth.forbidden", "{path}");
    }
    // Her own account, which is no administrator's read, is answered.
    assert_eq!(call(&hub, "GET", "/api/v1/users/me", &token).status, 200);
}

#[test]
fn the_identities_of_an_account_are_an_administrator_s_read_of_the_table() {
    let rule = |template: &str| {
        table()
            .iter()
            .find(|e| e.route.path == template && e.route.method.as_str() == "GET")
            .map(admin_read)
    };
    assert_eq!(rule("/api/v1/users/{name}/identities"), Some(true));
    for template in [
        "/api/v1/users",
        "/api/v1/users/{name}",
        "/api/v1/groups",
        "/api/v1/groups/{name}",
    ] {
        assert_eq!(rule(template), Some(true), "{template}");
    }
}

#[test]
fn the_fresh_sign_in_page_sends_a_browser_without_a_session_to_sign_in_and_back() {
    let hub = PlainHub::start(ON);
    let s = secret(1);
    let reply = hub.page(None, &fresh_path(&s, "abc"));
    assert_eq!(reply.status, 303, "{}", reply.text());
    let to = reply.header("location").unwrap();
    assert!(to.starts_with("/auth/signin?return="), "{to}");
    assert!(to.contains("auth%2Fdashboard%2Ffresh"), "{to}");
    // A link that is no link of the dashboard's is refused.
    let admin = hub.admin_person();
    for path in [
        "/auth/dashboard/fresh?challenge=short&state=abc",
        &format!(
            "/auth/dashboard/fresh?challenge={}&state=a%20b",
            challenge_of(&s)
        ),
    ] {
        let reply = hub.page(Some(&admin.cookie), path);
        assert_eq!(reply.status, 400, "{path}: {}", reply.text());
    }
}

#[test]
fn an_administrator_with_a_fresh_sign_in_goes_straight_on_to_the_exchange() {
    let hub = PlainHub::start(ON);
    let s = secret(1);
    let cookie = session_cookie(&hub, "admin", Some(now_millis() - 5 * MINUTE_MS));
    let reply = hub.page(Some(&cookie), &fresh_path(&s, "abc"));
    assert_eq!(reply.status, 303, "{}", reply.text());
    let to = reply.header("location").unwrap();
    assert!(to.starts_with("/auth/dashboard?challenge="), "{to}");
    assert!(to.ends_with("&state=abc"), "{to}");
    // And the exchange then gives a code.
    let reply = hub.page(Some(&cookie), to);
    assert_eq!(reply.status, 302, "{}", reply.text());
}

#[test]
fn the_password_again_keeps_the_session_and_makes_the_tokens_of_its_other_tabs_fresh() {
    let hub = PlainHub::start(ON);
    let s = secret(1);
    // An administrator whose sign-in is hours old, with two tabs.
    let cookie = session_cookie(&hub, "admin", Some(now_millis() - 180 * MINUTE_MS));
    let tab_one = token_of(&hub, &cookie);
    let tab_two = token_of(&hub, &cookie);
    for token in [&tab_one, &tab_two] {
        let reply = call(&hub, "GET", "/api/v1/users", token);
        assert_eq!(error_code(&reply), "auth.fresh_signin_required");
    }
    // The page asks for the password, and posts to itself, nowhere else.
    let page = hub.page(Some(&cookie), &fresh_path(&s, "abc"));
    assert_eq!(page.status, 200, "{}", page.text());
    let text = page.text();
    assert!(text.contains("name=\"password\""), "{text}");
    assert!(
        text.contains(&format!("value=\"{}\"", challenge_of(&s))),
        "{text}"
    );
    let policy = page.header("content-security-policy").unwrap();
    assert!(policy.contains(&dash_origin(&hub)), "{policy}");
    // A wrong password proves nothing and says so; it can be typed again.
    let wrong = post_form(
        &hub,
        &cookie,
        "/auth/dashboard/fresh",
        &fresh_body(&s, "abc", "not it"),
    );
    assert_eq!(wrong.status, 401, "{}", wrong.text());
    assert!(wrong.text().contains("name=\"password\""));
    assert_eq!(
        error_code(&call(&hub, "GET", "/api/v1/users", &tab_one)),
        "auth.fresh_signin_required"
    );
    // The right one: back to the exchange, and the same session is fresh.
    let right = post_form(
        &hub,
        &cookie,
        "/auth/dashboard/fresh",
        &fresh_body(&s, "abc", PASSWORD),
    );
    assert_eq!(right.status, 303, "{}", right.text());
    let to = right.header("location").unwrap();
    assert!(to.starts_with("/auth/dashboard?challenge="), "{to}");
    for token in [&tab_one, &tab_two] {
        let reply = call(&hub, "GET", "/api/v1/users", token);
        assert_eq!(reply.status, 200, "{}", reply.text());
    }
    // It is the session that was kept: no new one was made.
    let sessions = hub.runtime.block_on(async {
        use openseat_store::repo::{SessionRepo, UserRepo};
        let admin = hub.app.store.user_by_name("admin").await.unwrap().unwrap();
        hub.app.store.sessions_of_user(admin.id).await.unwrap()
    });
    assert_eq!(sessions.len(), 1, "no session was made");
    let proved = sessions[0]
        .signed_in_at
        .expect("the session holds the proof");
    assert!(now_millis() - proved < 5 * MINUTE_MS, "{proved}");
}

#[test]
fn a_post_to_the_fresh_page_from_another_origin_proves_nothing() {
    let hub = PlainHub::start(ON);
    let s = secret(1);
    let cookie = session_cookie(&hub, "admin", Some(now_millis() - 180 * MINUTE_MS));
    let token = token_of(&hub, &cookie);
    let body = fresh_body(&s, "abc", PASSWORD);
    // From the dashboard's own origin, with the cookie: a script of the
    // dashboard that knows the password cannot make the proof either.
    let origin = dash_origin(&hub);
    for (origin, site) in [
        (origin.as_str(), "same-site"),
        ("http://evil.test", "cross-site"),
    ] {
        let reply = common::http(
            hub.port,
            "POST",
            &hub.host(),
            "/auth/dashboard/fresh",
            &[
                ("Cookie", &cookie),
                ("Origin", origin),
                ("Sec-Fetch-Site", site),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            Some(body.as_bytes()),
        );
        assert_eq!(reply.status, 403, "{origin}: {}", reply.text());
    }
    assert_eq!(
        error_code(&call(&hub, "GET", "/api/v1/users", &token)),
        "auth.fresh_signin_required"
    );
}

#[test]
fn the_fresh_sign_in_is_for_an_administrator_and_for_the_session_that_proves_it() {
    let hub = PlainHub::start(ON);
    let s = secret(1);
    let alice = hub.person("alice", "publisher");
    // A publisher has nothing to prove here: the page and the form refuse.
    let reply = hub.page(Some(&alice.cookie), &fresh_path(&s, "abc"));
    assert_eq!(reply.status, 403, "{}", reply.text());
    let reply = post_form(
        &hub,
        &alice.cookie,
        "/auth/dashboard/fresh",
        &fresh_body(&s, "abc", PASSWORD),
    );
    assert_eq!(reply.status, 403, "{}", reply.text());
    // The proof of one session does not make another's fresh.
    let old = session_cookie(&hub, "admin", Some(now_millis() - 180 * MINUTE_MS));
    let other = session_cookie(&hub, "admin", Some(now_millis() - 200 * MINUTE_MS));
    let token_other = token_of(&hub, &other);
    let reply = post_form(
        &hub,
        &old,
        "/auth/dashboard/fresh",
        &fresh_body(&s, "abc", PASSWORD),
    );
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert_eq!(
        error_code(&call(&hub, "GET", "/api/v1/users", &token_other)),
        "auth.fresh_signin_required"
    );
    let token_old = token_of(&hub, &old);
    assert_eq!(call(&hub, "GET", "/api/v1/users", &token_old).status, 200);
}

#[test]
fn an_account_that_cannot_prove_a_fresh_sign_in_is_told_the_command_and_not_sent_on() {
    use openseat_store::repo::UserRepo;
    let hub = PlainHub::start(ON);
    let s = secret(1);
    let cookie = session_cookie(&hub, "admin", Some(now_millis() - 180 * MINUTE_MS));
    // No password the Hub can check, and no provider: the account is
    // treated as having none (DB-18, DB-24).
    hub.runtime.block_on(async {
        let mut admin = hub.app.store.user_by_name("admin").await.unwrap().unwrap();
        admin.password_hash = None;
        hub.app.store.update_user(&admin).await.unwrap();
    });
    for reply in [
        hub.page(Some(&cookie), &fresh_path(&s, "abc")),
        post_form(
            &hub,
            &cookie,
            "/auth/dashboard/fresh",
            &fresh_body(&s, "abc", PASSWORD),
        ),
    ] {
        assert_eq!(reply.status, 403, "{}", reply.text());
        let text = reply.text();
        assert!(text.contains("openseat login --admin"), "{text}");
        assert!(text.contains("openseat admin users"), "{text}");
        assert!(
            !text.contains("name=\"password\"") && !text.contains("provider</button>"),
            "{text}"
        );
        assert!(reply.header("location").is_none());
    }
    let token = token_of(&hub, &cookie);
    assert_eq!(
        error_code(&call(&hub, "GET", "/api/v1/users", &token)),
        "auth.fresh_signin_required"
    );
}

/// A server role of the given permissions, held by the new user `name`.
fn user_with_server_role(
    hub: &PlainHub,
    name: &str,
    key: &str,
    perms: openseat_types::permissions::PermSet,
    every_space: Option<&str>,
) {
    use openseat_store::model::{RolePerms, RoleRow, ServerRole};
    use openseat_store::repo::{RoleRepo, UserRepo};
    hub.person(name, "viewer");
    hub.runtime.block_on(async {
        let row = RoleRow {
            kind: openseat_types::permissions::RoleKind::Server,
            key: key.to_owned(),
            name: format!("role-of-{name}"),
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
        let written = hub.app.store.insert_role(&row).await.unwrap();
        hub.app
            .auth
            .roles_changed(written.access_revision)
            .await
            .unwrap();
        let mut user = hub.app.store.user_by_name(name).await.unwrap().unwrap();
        user.role = ServerRole::parse(key).unwrap();
        hub.app.store.update_user(&user).await.unwrap();
        hub.app.auth.cache().invalidate_user(user.id);
    });
}

#[test]
fn the_fresh_sign_in_page_is_offered_by_what_a_custom_role_holds() {
    use openseat_types::permissions::{Perm, PermSet};
    let hub = PlainHub::start(ON);
    let s = secret(1);
    // A role that reads the server's status holds more than its limited
    // power: the page asks for the password.
    user_with_server_role(
        &hub,
        "status-user",
        "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a71",
        PermSet::of(&[Perm::ServerStatusRead]),
        None,
    );
    let cookie = session_cookie(&hub, "status-user", Some(now_millis() - 180 * MINUTE_MS));
    let page = hub.page(Some(&cookie), &fresh_path(&s, "abc"));
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("name=\"password\""), "{}", page.text());
    // A role that only makes spaces holds nothing beyond its own access:
    // there is nothing to prove.
    user_with_server_role(
        &hub,
        "maker",
        "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a72",
        PermSet::of(&[Perm::ServerSpacesCreate]),
        None,
    );
    let cookie = session_cookie(&hub, "maker", Some(now_millis() - 180 * MINUTE_MS));
    let page = hub.page(Some(&cookie), &fresh_path(&s, "abc"));
    assert_eq!(page.status, 403, "{}", page.text());
}

/// A finished rebuild of the spaces `names` (by their ids, in order).
fn finished_rebuild(hub: &PlainHub, spaces: &[openseat_types::id::SpaceId]) -> String {
    use openseat_store::conformance::backends::{rebuild, rebuild_space};
    use openseat_store::repo::{RebuildRepo, SpaceRepo, UserRepo};
    use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
    hub.runtime.block_on(async {
        let admin = hub.app.store.user_by_name("admin").await.unwrap().unwrap();
        let mut row = rebuild(&admin);
        row.state = RebuildState::Finished;
        let mut rows = Vec::new();
        for (position, id) in spaces.iter().enumerate() {
            let space = hub.app.store.space(*id).await.unwrap().unwrap();
            let mut one = rebuild_space(&row, &space, position as i64);
            one.state = RebuildSpaceState::Succeeded;
            rows.push(one);
        }
        assert!(hub.app.store.insert_rebuild(&row, &rows).await.unwrap());
        format!("/api/v1/admin/rebuilds/{}", row.id)
    })
}

fn spaces_of(reply: &Reply) -> Vec<String> {
    reply.json()["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["space"].as_str().unwrap().to_owned())
        .collect()
}

/// `GET /admin/rebuilds/{id}` through the route itself: a reader with
/// `server.status.read` and a fresh sign-in reaches it by the dashboard's
/// token (the `admin` scope of a token is for holders of `admin` until the
/// scopes follow roles).
#[test]
fn a_rebuild_shows_each_reader_the_spaces_it_may_open_and_a_deleted_one_to_a_reader_of_all() {
    use openseat_store::repo::SpaceRepo;
    use openseat_types::permissions::{Perm, PermSet};
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    hub.person("alice", "publisher");
    let report = hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    let gone = hub.add_space("gone", "alice", Visibility::Private, None, "static", 2);
    let path = finished_rebuild(&hub, &[report, gone]);
    hub.runtime.block_on(async {
        let space = hub.app.store.space(gone).await.unwrap().unwrap();
        hub.app
            .store
            .delete_space(gone, space.revision)
            .await
            .unwrap();
    });
    let read = |name: &str| {
        let cookie = session_cookie(&hub, name, Some(now_millis()));
        let token = token_of(&hub, &cookie);
        call(&hub, "GET", &path, &token)
    };
    // The seeded administrator is shown every row, a deleted space's too.
    let reply = read("admin");
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(spaces_of(&reply), ["report", "gone"]);
    // A reader of the server's status that opens no space sees none.
    user_with_server_role(
        &hub,
        "status-user",
        "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a73",
        PermSet::of(&[Perm::ServerStatusRead]),
        None,
    );
    let reply = read("status-user");
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(spaces_of(&reply).is_empty(), "{}", reply.text());
    // One whose role reaches every space (read-only) sees them all.
    user_with_server_role(
        &hub,
        "all-reader",
        "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a74",
        PermSet::of(&[Perm::ServerStatusRead]),
        Some("viewer"),
    );
    let reply = read("all-reader");
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(spaces_of(&reply), ["report", "gone"]);
}

/// The row of a deleted space is not shown for a new space of the same
/// name: the rows are looked up by id.
#[test]
fn a_rebuild_row_of_a_deleted_space_is_not_taken_for_a_new_space_of_its_name() {
    use openseat_store::repo::SpaceRepo;
    use openseat_types::permissions::{Perm, PermSet};
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    hub.person("alice", "publisher");
    let old = hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    let path = finished_rebuild(&hub, &[old]);
    hub.runtime.block_on(async {
        let space = hub.app.store.space(old).await.unwrap().unwrap();
        hub.app
            .store
            .delete_space(old, space.revision)
            .await
            .unwrap();
    });
    // Every account opens the new space of the old name.
    hub.add_space("report", "alice", Visibility::AllUsers, None, "static", 3);
    user_with_server_role(
        &hub,
        "status-user",
        "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a75",
        PermSet::of(&[Perm::ServerStatusRead]),
        None,
    );
    let cookie = session_cookie(&hub, "status-user", Some(now_millis()));
    let token = token_of(&hub, &cookie);
    let reply = call(&hub, "GET", &path, &token);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(spaces_of(&reply).is_empty(), "{}", reply.text());
}

/// The consent page, as a browser gets it, names who controls a space by
/// what their roles hold: the people the owner lets deploy, by the
/// permission `space.deploy`, and not those whose role only reads.
#[test]
fn the_consent_page_a_browser_gets_names_the_holders_of_deploy_by_the_permission() {
    use openseat_store::model::{Attachment, Connection, SealedTokens, SpaceRole};
    use openseat_store::repo::{IntegrationRepo, UserRepo};
    use openseat_types::api::hub_socket::AttachedAs;
    use openseat_types::api::integrations::{
        ConnectionState, Endpoints, IntegrationKind, Template,
    };
    use openseat_types::id::{ConnectionId, IntegrationId};
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.person("ci-user", "publisher");
    hub.person("auditor-user", "publisher");
    hub.group("ci", &["ci-user"]);
    hub.group("auditors", &["auditor-user"]);
    let space = hub.add_space("sales", "alice", Visibility::Private, None, "static", 1);
    let mut roles = Vec::new();
    for (name, perms) in [
        ("deployer", json!(["space.deploy", "space.open"])),
        ("log-reader", json!(["space.logs.read", "space.open"])),
    ] {
        let body = json!({"kind": "space", "name": name, "permissions": perms}).to_string();
        let made = hub.api("POST", "/api/v1/roles", Some(&hub.admin), Some(&body));
        assert_eq!(made.status, 201, "{}", made.text());
        roles.push(SpaceRole::parse(made.json()["key"].as_str().unwrap()).unwrap());
    }
    hub.grant_group(space, "ci", roles[0]);
    hub.grant_group(space, "auditors", roles[1]);
    // An integration the space uses for its viewers, and a working
    // connection of alice's.
    hub.runtime.block_on(async {
        let store = &hub.app.store;
        let alice = store.user_by_name("alice").await.unwrap().unwrap();
        let integration = openseat_store::model::Integration {
            id: IntegrationId::new(),
            created_at: 0,
            updated_at: 0,
            revision: 1,
            name: "o2".into(),
            display_name: "Generic".into(),
            template: Template::Oauth2,
            kind: IntegrationKind::User,
            base_url: None,
            endpoints: Some(Endpoints {
                authorize_url: "https://auth.example.test/authorize".into(),
                token_url: "https://auth.example.test/token".into(),
                userinfo_url: None,
                revoke_url: None,
                account_id_field: None,
                account_name_field: None,
            }),
            client_id: "client".into(),
            client_secret_key_id: String::new(),
            client_secret_ciphertext: Vec::new(),
            scopes: vec!["files".into()],
        };
        store.insert_integration(&integration).await.unwrap();
        store
            .put_attachment(
                &Attachment {
                    space_id: space,
                    integration_id: integration.id,
                    attached_as: AttachedAs::Viewer,
                    attached_by: alice.id,
                    attached_at: 0,
                },
                openseat_store::model::Owner::User(alice.id),
            )
            .await
            .unwrap();
        store
            .put_connection(&Connection {
                id: ConnectionId::new(),
                created_at: 0,
                updated_at: 0,
                revision: 1,
                user_id: alice.id,
                integration_id: integration.id,
                account_id: "a-1".into(),
                account_name: "alice at the service".into(),
                tokens: SealedTokens {
                    key_id: String::new(),
                    access_ciphertext: Vec::new(),
                    refresh_ciphertext: None,
                    access_expires_at: None,
                },
                granted_scopes: vec!["files".into()],
                state: ConnectionState::Ok,
                generation: 1,
                connected_at: 0,
            })
            .await
            .unwrap();
    });
    let page = hub.page(
        Some(&alice.cookie),
        &format!("/auth/connect?space={space}&integration=o2"),
    );
    assert_eq!(page.status, 200, "{}", page.text());
    let text = page.text();
    assert!(text.contains("<strong>ci</strong>"), "{text}");
    assert!(!text.contains("auditors"), "{text}");
    assert!(text.contains("alice"), "{text}");
}

/// A shown token names only the spaces the dashboard may open now, and
/// counts the others.
#[test]
fn a_shown_token_names_the_spaces_the_dashboard_may_open_now() {
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    hub.person("alice", "publisher");
    hub.add_space("open", "alice", Visibility::AllUsers, None, "", 1);
    hub.add_space("shut", "alice", Visibility::Private, None, "", 1);
    let admin_cookie = unproven_cookie(&hub, "admin");
    let stale = token_of(&hub, &admin_cookie);
    let fresh = token_of(&hub, &hub.admin_person().cookie);
    let made = hub.api(
        "POST",
        "/api/v1/tokens",
        Some(&hub.admin),
        Some(r#"{"label": "ro", "scopes": ["read"]}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/tokens/{id}");
    let named = |token: &str| {
        let reply = call(&hub, "GET", &path, token);
        assert_eq!(reply.status, 200, "{}", reply.text());
        let gives = reply.json()["gives"][0].clone();
        (gives["spaces"].clone(), gives["spaces_more"].clone())
    };
    assert_eq!(
        named(&fresh),
        (serde_json::json!(["open", "shut"]), serde_json::json!(0))
    );
    assert_eq!(
        named(&stale),
        (serde_json::json!(["open"]), serde_json::json!(1))
    );
}

/// `my_permissions` says what the account holds, narrowed for the
/// dashboard's token with no fresh sign-in as the routes are, and never by
/// a token's scope (design AC6, D11).
#[test]
fn my_permissions_follow_the_fresh_sign_in_on_the_dashboard() {
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    hub.person("alice", "publisher");
    hub.add_space("sales", "alice", Visibility::AllUsers, None, "", 1);
    let admin_cookie = unproven_cookie(&hub, "admin");
    let stale = token_of(&hub, &admin_cookie);
    let fresh = token_of(&hub, &hub.admin_person().cookie);
    let made = hub.api(
        "POST",
        "/api/v1/tokens",
        Some(&hub.admin),
        Some(r#"{"label": "ro", "scopes": ["read"]}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let read = made.json()["value"].as_str().unwrap().to_owned();

    // What a token sees of `sales`: its role and permissions, as the list
    // and the space itself give them.
    let seen = |reply: Reply, one: Reply| {
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(one.status, 200, "{}", one.text());
        let listed = reply.json()["items"][0].clone();
        assert_eq!(listed["name"], "sales", "{}", reply.text());
        assert_eq!(
            one.json()["my_permissions"],
            listed["my_permissions"],
            "{}",
            one.text()
        );
        (
            listed["my_role"].clone(),
            listed["my_permissions"].as_array().unwrap().len(),
        )
    };
    let paths = ["/api/v1/spaces", "/api/v1/spaces/sales"];
    let [of_fresh, of_stale] = [&fresh, &stale].map(|token| {
        seen(
            call(&hub, "GET", paths[0], token),
            call(&hub, "GET", paths[1], token),
        )
    });
    let of_read = seen(
        hub.api("GET", paths[0], Some(&read), None),
        hub.api("GET", paths[1], Some(&read), None),
    );
    assert_eq!(of_fresh.0, of_stale.0);
    assert!(of_fresh.1 >= 16, "{of_fresh:?}");
    assert_eq!(of_read.1, of_fresh.1);
    assert!(of_stale.1 < 4, "{of_stale:?}");
}

/// Whom a role reaches is a read of the accounts: shown to who may read them,
/// after a fresh sign-in, and left out without a refusal otherwise.
#[test]
fn the_dashboard_reads_the_holders_of_a_role_only_after_a_fresh_sign_in() {
    use openseat_store::model::SpaceRole;
    use openseat_store::repo::RoleRepo;
    use openseat_types::permissions::RoleKind;
    use openseat_types::project::Visibility;
    let hub = PlainHub::start(ON);
    let _ = hub.person("pub-owner", "publisher");
    let _ = hub.person("vwr", "viewer");
    let make = |body: serde_json::Value| {
        let made = hub.api(
            "POST",
            "/api/v1/roles",
            Some(&hub.admin),
            Some(&body.to_string()),
        );
        assert_eq!(made.status, 201, "{}", made.text());
    };
    make(json!({ "kind": "space", "name": "deployer",
        "permissions": ["space.open", "space.deployments.read", "space.settings.read",
            "space.deploy"] }));
    make(json!({ "kind": "server", "name": "account-reader",
        "permissions": ["server.users.read"] }));
    let key = hub
        .runtime
        .block_on(hub.app.store.role_by_name(RoleKind::Space, "deployer"))
        .unwrap()
        .unwrap()
        .key;
    let sales = hub.add_space(
        "sales",
        "pub-owner",
        Visibility::Private,
        None,
        "static",
        plain_hub::T0 + 1,
    );
    hub.grant_user(sales, "vwr", SpaceRole::parse(&key).unwrap());
    let token = hub.api(
        "POST",
        "/api/v1/tokens",
        Some(&hub.admin),
        Some(r#"{"label":"ci","scopes":["space-role:deployer:sales"]}"#),
    );
    assert_eq!(token.status, 201, "{}", token.text());
    let _ = hub.person("reader", "account-reader");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let read = |name: &str, age_minutes: i64| {
        let cookie = session_cookie(&hub, name, Some(now - age_minutes * 60_000));
        let token = token_of(&hub, &cookie);
        let list = call(&hub, "GET", "/api/v1/roles", &token);
        assert_eq!(list.status, 200, "{name}: {}", list.text());
        let one = call(&hub, "GET", "/api/v1/roles/space/deployer", &token);
        assert_eq!(one.status, 200, "{name}: {}", one.text());
        let listed = list.json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "deployer")
            .unwrap()
            .clone();
        (listed, one.json())
    };
    let (listed, one) = read("admin", 0);
    assert_eq!(listed["holders"]["rules"], 1, "{listed}");
    assert_eq!(one["holders"]["rules"], 1, "{one}");
    assert_eq!(one["followers"].as_array().map(Vec::len), Some(1), "{one}");
    // An older sign-in, and a role that reads no account: the same roles,
    // without whom they reach.
    for (name, age) in [("admin", 16), ("pub-owner", 0), ("reader", 16)] {
        let (listed, one) = read(name, age);
        for role in [&listed, &one] {
            assert!(role.get("holders").is_none(), "{name}: {role}");
            assert!(role.get("followers").is_none(), "{name}: {role}");
        }
    }
    // Who reads the accounts and manages no token sees the first and not
    // the second.
    let (listed, one) = read("reader", 0);
    assert_eq!(listed["holders"]["rules"], 1, "{listed}");
    assert_eq!(one["holders"]["rules"], 1, "{one}");
    assert!(one.get("followers").is_none(), "{one}");
}
