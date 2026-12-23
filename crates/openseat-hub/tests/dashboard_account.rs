//! The password page and the API tokens page (dashboard D2a, DB-17): the
//! fresh proof on the page itself, the same rule for a session cookie in
//! the API, the password change that keeps the session and revokes every
//! token, and "sign out everywhere else". The Hub is the real one behind
//! its real listener, built inside the test process so that a test can
//! move the clock that sign-in goes by. The sign-in at a provider is in
//! `sign_in.rs`.

mod common;

use common::{Jar, Reply, http};
use openseat_auth::Clock;
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::ServerRole;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PASSWORD: &str = "a password of the test";
const NEW_PASSWORD: &str = "another password of the test";
const MINUTE: i64 = 60_000;

/// The clock of the host, moved forward by what a test adds.
#[derive(Default)]
struct MovedClock(AtomicI64);

impl Clock for MovedClock {
    fn now(&self) -> i64 {
        let real = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        real + self.0.load(Ordering::Relaxed)
    }
}

struct World {
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    clock: Arc<MovedClock>,
    _stop: tokio::sync::watch::Sender<bool>,
    /// Tokens, with every scope of the user, from a sign-in just now.
    pat: String,
    admin: String,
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

impl World {
    fn start() -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let config = HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n\
             [safeguards]\nallow_unprotected = true\n{1}",
            dir.path().display(),
            openseat_store::testing_postgres::database_table_for(dir.path())
        ))
        .unwrap();
        listener::install_crypto_provider();
        let clock = Arc::new(MovedClock::default());
        let (app, pat, admin) = runtime.block_on(async {
            let app = startup::build_with_clock(config, None, clock.clone())
                .await
                .unwrap();
            let otp = app.auth.init_admin("admin", None).await.unwrap().password;
            let admin_token = token_for(&app, "admin", &otp, true).await;
            let admin = app
                .auth
                .authenticate_bearer(&admin_token, None)
                .await
                .unwrap();
            let made = app
                .auth
                .create_user(&admin, "pat", None, ServerRole::Publisher)
                .await
                .unwrap();
            let pat = token_for(&app, "pat", &made.password, false).await;
            (app, pat, admin_token)
        });
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = startup::server(&app);
        runtime.spawn(async move {
            let tcp = tokio::net::TcpListener::from_std(held).unwrap();
            listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
        });
        World {
            runtime,
            _dir: dir,
            port,
            app,
            clock,
            _stop: stop,
            pat,
            admin,
        }
    }

    fn host(&self) -> String {
        format!("localhost:{}", self.port)
    }

    fn origin(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    fn advance(&self, by: i64) {
        self.clock.0.fetch_add(by, Ordering::Relaxed);
    }

    /// An API request with a token.
    fn api(&self, method: &str, path: &str, token: &str, json: Option<&str>) -> Reply {
        let bearer = format!("Bearer {token}");
        let mut headers = vec![("Authorization", bearer.as_str())];
        if json.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        http(
            self.port,
            method,
            &self.host(),
            path,
            &headers,
            json.map(str::as_bytes),
        )
    }

    /// An API request that carries the session cookie and the page's
    /// `Origin`, as a script of the Hub's own page would send it.
    fn api_by_cookie(&self, jar: &Jar, method: &str, path: &str, json: Option<&str>) -> Reply {
        let cookies = jar.header();
        let origin = self.origin();
        let mut headers = vec![("Cookie", cookies.as_str()), ("Origin", origin.as_str())];
        if json.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        http(
            self.port,
            method,
            &self.host(),
            path,
            &headers,
            json.map(str::as_bytes),
        )
    }

    /// A page of the Hub; `form` makes it a `POST` with the page's own
    /// `Origin`.
    fn browse(&self, jar: &mut Jar, method: &str, path: &str, form: Option<&str>) -> Reply {
        let cookies = jar.header();
        let origin = self.origin();
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if !cookies.is_empty() {
            headers.push(("Cookie", &cookies));
        }
        if form.is_some() {
            headers.push(("Origin", &origin));
            headers.push(("Content-Type", "application/x-www-form-urlencoded"));
        }
        let reply = http(
            self.port,
            method,
            &self.host(),
            path,
            &headers,
            form.map(str::as_bytes),
        );
        jar.take(&reply);
        reply
    }

    /// Signs `name` in on the sign-in page.
    fn sign_in(&self, name: &str) -> Jar {
        let mut jar = Jar::default();
        let form = format!("username={name}&password={}&return=%2F", plus(PASSWORD));
        let reply = self.browse(&mut jar, "POST", "/auth/signin", Some(&form));
        assert_eq!(reply.status, 303, "{}", reply.text());
        jar
    }
}

fn plus(text: &str) -> String {
    text.replace(' ', "+")
}

/// The value of a token that a page shows once.
fn shown_value(reply: &Reply) -> String {
    let text = reply.text();
    text.split("<code class=\"value\">")
        .nth(1)
        .and_then(|rest| rest.split('<').next())
        .unwrap_or_else(|| panic!("no value on the page: {text}"))
        .to_owned()
}

/// The form of a page that makes a token.
fn token_form(label: &str, extra: &str, password: &str) -> String {
    format!(
        "label={label}&expires=30&space=&{extra}&password={}",
        plus(password)
    )
}

#[test]
fn the_pages_are_for_the_signed_in_have_no_script_and_escape_what_users_wrote() {
    let w = World::start();
    for path in ["/auth/account/password", "/auth/account/tokens"] {
        let mut nobody = Jar::default();
        let out = w.browse(&mut nobody, "GET", path, None);
        assert_eq!(out.status, 303, "{path}");
        assert_eq!(
            out.header("location").map(str::to_owned),
            Some(format!(
                "/auth/signin?return={}",
                openseat_types::api::encode_segment(path)
            ))
        );
        // A token is no way into a page.
        let by_token = w.api("GET", path, &w.pat, None);
        assert_eq!(by_token.status, 303, "{path}");
    }
    // A label that tries to break out of the page.
    let evil = "<script>alert(1)</script>";
    let made = w.api(
        "POST",
        "/api/v1/tokens",
        &w.pat,
        Some(&format!(r#"{{"label":"{evil}","scopes":["read"]}}"#)),
    );
    assert_eq!(made.status, 201, "{}", made.text());

    let mut jar = w.sign_in("pat");
    let account = w.browse(&mut jar, "GET", "/auth/account", None).text();
    assert!(
        account.contains("href=\"/auth/account/password\""),
        "{account}"
    );
    assert!(
        account.contains("href=\"/auth/account/tokens\""),
        "{account}"
    );
    for path in ["/auth/account/password", "/auth/account/tokens"] {
        let page = w.browse(&mut jar, "GET", path, None);
        assert_eq!(page.status, 200, "{path}");
        assert_eq!(
            page.header("content-type"),
            Some("text/html; charset=utf-8")
        );
        let policy = page.header("content-security-policy").unwrap();
        assert!(
            policy.contains("default-src 'none'") && policy.contains("form-action 'self'"),
            "{policy}"
        );
        let text = page.text();
        let lower = text.to_lowercase();
        assert!(
            !lower.contains("<script") && !lower.contains(" style="),
            "{path}"
        );
        assert!(!lower.contains(" onclick="), "{path}");
    }
    let tokens = w
        .browse(&mut jar, "GET", "/auth/account/tokens", None)
        .text();
    assert!(
        tokens.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{tokens}"
    );
    assert!(!tokens.contains(evil), "{tokens}");
    // Only the user's own tokens: the administrator's are not listed.
    assert!(!tokens.contains("label\">admin"), "{tokens}");
    assert_eq!(tokens.matches("<dt>Label</dt>").count(), 2, "{tokens}");
}

#[test]
fn a_token_is_made_on_the_page_only_with_the_password_typed_again() {
    let w = World::start();
    let mut jar = w.sign_in("pat");
    let page = w
        .browse(&mut jar, "GET", "/auth/account/tokens", None)
        .text();
    assert!(page.contains("name=\"password\""), "{page}");
    // No password, a wrong one: nothing is made.
    for password in ["", "not the password at all"] {
        let reply = w.browse(
            &mut jar,
            "POST",
            "/auth/account/tokens",
            Some(&token_form("one", "read=on", password)),
        );
        assert_eq!(reply.status, 401, "{}", reply.text());
        assert!(!reply.text().contains("class=\"value\""));
    }
    let listed = w.api("GET", "/api/v1/tokens", &w.pat, None).json();
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["label"] != "one")
    );
    // Even a session that signed in a moment ago needs the password.
    let made = w.browse(
        &mut jar,
        "POST",
        "/auth/account/tokens",
        Some(&token_form("one", "read=on&deploy=on", PASSWORD)),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    // The page with the token in it is never kept by a cache.
    assert_eq!(made.header("cache-control"), Some("no-store"));
    let value = shown_value(&made);
    assert!(made.text().contains("read deploy"), "{}", made.text());
    let by_value = w.api("GET", "/api/v1/tokens", &value, None);
    assert_eq!(by_value.status, 200, "{}", by_value.text());
    // The value is shown once: the page lists the token without it, and
    // with no use yet.
    let again = w
        .browse(&mut jar, "GET", "/auth/account/tokens", None)
        .text();
    assert!(!again.contains(&value), "{again}");
    assert!(again.contains("<dd>one</dd>"), "{again}");
    // It was used just now, so the list shows a time for it.
    assert!(again.contains("<dt>Last used</dt>"), "{again}");
    // The Hub writes that time behind the answer, so it may come a moment later.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mine = loop {
        let used = w.api("GET", "/api/v1/tokens", &w.pat, None).json();
        let mine = used["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["label"] == "one")
            .unwrap()
            .clone();
        if mine["last_used_at"].is_string() {
            break mine;
        }
        assert!(std::time::Instant::now() < until, "{mine}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let id = mine["id"].as_str().unwrap().to_owned();

    // Scopes, a space, an expiry, a label: each refused when it is wrong.
    for (form, status) in [
        (token_form("x", "", PASSWORD), 400),
        (
            format!(
                "label=x&expires=7&space=&read=on&password={}",
                plus(PASSWORD)
            ),
            400,
        ),
        (
            format!(
                "label=x&expires=30&space=No+Name&deploy=on&password={}",
                plus(PASSWORD)
            ),
            400,
        ),
        // A publisher has no `admin` scope to give.
        (token_form("x", "admin=on", PASSWORD), 403),
    ] {
        let reply = w.browse(&mut jar, "POST", "/auth/account/tokens", Some(&form));
        assert_eq!(reply.status, status, "{form}: {}", reply.text());
        assert!(!reply.text().contains("class=\"value\""));
    }
    let one_space = w.browse(
        &mut jar,
        "POST",
        "/auth/account/tokens",
        Some(&format!(
            "label=demo&expires=30&space=demo&deploy=on&run=on&password={}",
            plus(PASSWORD)
        )),
    );
    assert_eq!(one_space.status, 201, "{}", one_space.text());
    assert!(
        one_space.text().contains("deploy:demo run:demo"),
        "{}",
        one_space.text()
    );

    // Revoking: the user's own token stops working at once; another
    // user's is not touched, though its id is posted.
    let admin_tokens = w.api("GET", "/api/v1/tokens", &w.admin, None).json();
    let theirs = admin_tokens["items"][0]["id"].as_str().unwrap().to_owned();
    let revoked = w.browse(
        &mut jar,
        "POST",
        &format!("/auth/account/tokens/{theirs}/revoke"),
        Some(""),
    );
    assert_eq!(revoked.status, 303);
    assert_eq!(w.api("GET", "/api/v1/tokens", &w.admin, None).status, 200);
    let revoked = w.browse(
        &mut jar,
        "POST",
        &format!("/auth/account/tokens/{id}/revoke"),
        Some(""),
    );
    assert_eq!(revoked.status, 303);
    assert_eq!(w.api("GET", "/api/v1/tokens", &value, None).status, 401);

    // The administrator may give `admin`, and sees the box for it.
    let mut admin_jar = w.sign_in("admin");
    let page = w
        .browse(&mut admin_jar, "GET", "/auth/account/tokens", None)
        .text();
    assert!(page.contains("name=\"admin\""), "{page}");
    assert!(
        !w.browse(&mut jar, "GET", "/auth/account/tokens", None)
            .text()
            .contains("name=\"admin\"")
    );
    let made = w.browse(
        &mut admin_jar,
        "POST",
        "/auth/account/tokens",
        Some(&token_form("root", "admin=on", PASSWORD)),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    assert!(made.text().contains("<dd>admin</dd>"), "{}", made.text());

    // A form from another origin is refused, as the other forms are.
    let cookies = jar.header();
    let forged = http(
        w.port,
        "POST",
        &w.host(),
        "/auth/account/tokens",
        &[
            ("Cookie", &cookies),
            ("Origin", "https://evil.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(token_form("forged", "read=on", PASSWORD).as_bytes()),
    );
    assert_eq!(forged.status, 403, "{}", forged.text());
}

#[test]
fn a_page_proof_does_not_depend_on_how_old_the_session_is_but_the_password_does() {
    let w = World::start();
    let mut jar = w.sign_in("pat");
    // The session is an hour old: the page still makes the token for
    // whoever types the password, and for no one else.
    w.advance(60 * MINUTE);
    let reply = w.browse(
        &mut jar,
        "POST",
        "/auth/account/tokens",
        Some(&token_form("late", "read=on", "")),
    );
    assert_eq!(reply.status, 401, "{}", reply.text());
    let reply = w.browse(
        &mut jar,
        "POST",
        "/auth/account/tokens",
        Some(&token_form("late", "read=on", PASSWORD)),
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
}

/// The principal of a new sign-in session of `name`, as the Hub makes it
/// from a cookie.
async fn session_of(w: &World, name: &str) -> openseat_auth::Principal {
    let client: IpAddr = [127, 0, 0, 1].into();
    let signed_in = w.app.auth.sign_in(name, PASSWORD, client).await.unwrap();
    w.app
        .auth
        .authenticate_session(&signed_in.value, Some(client))
        .await
        .unwrap()
}

fn new_token(scope: openseat_types::api::tokens::TokenScope) -> openseat_auth::token::NewToken {
    openseat_auth::token::NewToken {
        label: "api".to_owned(),
        scopes: vec![scope.into()],
        expires_at: None,
        user: None,
    }
}

#[test]
fn a_session_older_than_the_proof_cannot_make_a_token_through_the_api() {
    use openseat_types::api::tokens::TokenScope;
    let w = World::start();
    let pat_jar = w.sign_in("pat");
    let admin_jar = w.sign_in("admin");
    let body = |scope: &str| format!(r#"{{"label":"api","scopes":["{scope}"]}}"#);

    // The Hub's API takes a token and no cookie: a cookie, stolen or not,
    // makes nothing through the routes of the API, at any age.
    for age in [0, 6 * MINUTE] {
        w.advance(age);
        for (jar, scope) in [(&pat_jar, "read"), (&admin_jar, "admin")] {
            let made = w.api_by_cookie(jar, "POST", "/api/v1/tokens", Some(&body(scope)));
            assert_eq!(made.status, 401, "{scope}: {}", made.text());
            assert_eq!(made.json()["code"], "auth.invalid_credentials");
        }
    }
    let listed = w.api("GET", "/api/v1/tokens", &w.admin, None).json();
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["label"] != "api"),
        "{listed}"
    );

    // The call the API's handler makes, with a session as the caller: the
    // rule holds there, for every scope, so a cookie that reached it some
    // other way would make nothing either. Within five minutes of the
    // sign-in it may, as before; after them it may not.
    let auth = &w.app.auth;
    w.runtime.block_on(async {
        let pat = session_of(&w, "pat").await;
        let admin = session_of(&w, "admin").await;
        w.advance(4 * MINUTE);
        let made = auth.create_token(&pat, new_token(TokenScope::Read)).await;
        assert!(made.is_ok(), "{made:?}");
        w.advance(2 * MINUTE);
        for (who, scope) in [
            (&pat, TokenScope::Read),
            (&pat, TokenScope::DEPLOY),
            (&pat, TokenScope::RUN),
            (&admin, TokenScope::Read),
            (&admin, TokenScope::Admin),
        ] {
            let err = auth
                .create_token(who, new_token(scope.clone()))
                .await
                .unwrap_err();
            assert_eq!(
                err.code,
                openseat_types::ErrorCode::AuthRecentSigninRequired,
                "{scope}"
            );
            assert!(err.message.contains("five minutes"), "{}", err.message);
        }
        // A session that signed in a moment ago makes one again.
        let fresh = session_of(&w, "admin").await;
        let made = auth
            .create_token(&fresh, new_token(TokenScope::Admin))
            .await;
        assert!(made.is_ok(), "{made:?}");
    });

    // The page does not make one for the cookie alone.
    let mut stolen = pat_jar;
    let reply = w.browse(
        &mut stolen,
        "POST",
        "/auth/account/tokens",
        Some(&token_form("api", "read=on&admin=on", "")),
    );
    assert_eq!(reply.status, 401, "{}", reply.text());

    // A caller that is a token is not asked for a proof: its own scopes
    // rule, as they did.
    let by_token = w.api("POST", "/api/v1/tokens", &w.pat, Some(&body("read")));
    assert_eq!(by_token.status, 201, "{}", by_token.text());
    let admin_by_token = w.api("POST", "/api/v1/tokens", &w.admin, Some(&body("admin")));
    assert_eq!(admin_by_token.status, 201, "{}", admin_by_token.text());
}

#[test]
fn the_password_is_changed_with_the_current_one_and_the_session_and_only_it_stays() {
    let w = World::start();
    let mut jar = w.sign_in("pat");
    let mut other = w.sign_in("pat");
    let page = w
        .browse(&mut jar, "GET", "/auth/account/password", None)
        .text();
    assert!(page.contains("name=\"current_password\""), "{page}");
    assert!(page.contains("revokes every API token"), "{page}");
    assert!(page.contains("Sign out everywhere else"), "{page}");

    let form = |current: &str, new: &str, again: &str| {
        format!(
            "current_password={}&new_password={}&new_password_again={}",
            plus(current),
            plus(new),
            plus(again)
        )
    };
    // Wrong current password, two new ones that differ, a short one, one
    // that is the same as the old.
    for (body, status) in [
        (form("not the password", NEW_PASSWORD, NEW_PASSWORD), 401),
        (form(PASSWORD, NEW_PASSWORD, "something else entirely"), 400),
        (form(PASSWORD, "short", "short"), 400),
        (form(PASSWORD, PASSWORD, PASSWORD), 400),
    ] {
        let reply = w.browse(&mut jar, "POST", "/auth/account/password", Some(&body));
        assert_eq!(reply.status, status, "{body}: {}", reply.text());
        assert!(reply.text().contains("name=\"current_password\""));
    }
    assert_eq!(w.api("GET", "/api/v1/tokens", &w.pat, None).status, 200);

    let reply = w.browse(
        &mut jar,
        "POST",
        "/auth/account/password",
        Some(&form(PASSWORD, NEW_PASSWORD, NEW_PASSWORD)),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let text = reply.text();
    assert!(text.contains("stay signed in"), "{text}");
    assert!(
        text.contains("Every API token of yours is revoked"),
        "{text}"
    );
    // This session stays; the other ended; every token is gone.
    assert_eq!(
        w.browse(&mut jar, "GET", "/auth/account/password", None)
            .status,
        200
    );
    assert_eq!(
        w.browse(&mut other, "GET", "/auth/account/password", None)
            .status,
        303
    );
    assert_eq!(w.api("GET", "/api/v1/tokens", &w.pat, None).status, 401);
    // The new password signs in; the old one does not.
    let mut fresh = Jar::default();
    let old = format!("username=pat&password={}&return=%2F", plus(PASSWORD));
    assert_eq!(
        w.browse(&mut fresh, "POST", "/auth/signin", Some(&old))
            .status,
        401
    );
    let new = format!("username=pat&password={}&return=%2F", plus(NEW_PASSWORD));
    assert_eq!(
        w.browse(&mut fresh, "POST", "/auth/signin", Some(&new))
            .status,
        303
    );

    // The form of another origin is refused.
    let cookies = jar.header();
    let forged = http(
        w.port,
        "POST",
        &w.host(),
        "/auth/account/password",
        &[
            ("Cookie", &cookies),
            ("Origin", "https://evil.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(form(NEW_PASSWORD, PASSWORD, PASSWORD).as_bytes()),
    );
    assert_eq!(forged.status, 403, "{}", forged.text());
}

#[test]
fn sign_out_everywhere_else_ends_the_other_sessions_and_keeps_this_one_and_the_tokens() {
    let w = World::start();
    let mut here = w.sign_in("pat");
    let mut there = w.sign_in("pat");
    let mut admin = w.sign_in("admin");
    let reply = w.browse(&mut here, "POST", "/auth/account/sign-out-others", Some(""));
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(reply.text().contains("This one stays"), "{}", reply.text());
    assert_eq!(
        w.browse(&mut here, "GET", "/auth/account/tokens", None)
            .status,
        200
    );
    assert_eq!(
        w.browse(&mut there, "GET", "/auth/account/tokens", None)
            .status,
        303
    );
    // Another user's sessions and the user's tokens are not touched.
    assert_eq!(
        w.browse(&mut admin, "GET", "/auth/account/tokens", None)
            .status,
        200
    );
    assert_eq!(w.api("GET", "/api/v1/tokens", &w.pat, None).status, 200);
    // Signed out: to the sign-in page.
    let mut nobody = Jar::default();
    let out = w.browse(
        &mut nobody,
        "POST",
        "/auth/account/sign-out-others",
        Some(""),
    );
    assert_eq!(out.status, 303);
}

/// The form token in a page.
fn form_token(html: &str) -> String {
    html.split("name=\"form_token\" value=\"")
        .nth(1)
        .expect("a form token")
        .split('"')
        .next()
        .unwrap()
        .to_owned()
}

/// The address that ends the session the page marks as this one.
fn own_end_action(html: &str) -> String {
    html.split("(this session)")
        .nth(1)
        .expect("a marked session")
        .split("action=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn sessions_page_shows_when_each_began_and_was_last_used_and_marks_this_one() {
    let w = World::start();
    let mut here = w.sign_in("pat");
    let _there = w.sign_in("pat");
    let mut admin = w.sign_in("admin");
    let mut nobody = Jar::default();
    let out = w.browse(&mut nobody, "GET", "/auth/account/sessions", None);
    assert_eq!(out.status, 303);
    assert!(out.header("location").unwrap().starts_with("/auth/signin"));
    let page = w.browse(&mut here, "GET", "/auth/account/sessions", None);
    assert_eq!(page.status, 200, "{}", page.text());
    let html = page.text();
    assert_eq!(html.matches("(this session)").count(), 1);
    assert_eq!(html.matches("<dt>Began</dt>").count(), 2);
    assert_eq!(html.matches("<dt>Last used</dt>").count(), 2);
    assert_eq!(html.matches("End this session").count(), 2);
    assert!(!html.contains("<script"));
    // The administrator's own session is on the administrator's page, and
    // on no one else's.
    let mine = w
        .browse(&mut admin, "GET", "/auth/account/sessions", None)
        .text();
    assert_eq!(mine.matches("End this session").count(), 1);
    let account = w.browse(&mut here, "GET", "/auth/account", None).text();
    assert!(account.contains("href=\"/auth/account/sessions\""));
}

#[test]
fn sessions_page_ends_one_and_all_the_others_under_the_form_token() {
    let w = World::start();
    let mut here = w.sign_in("pat");
    let mut there = w.sign_in("pat");
    let mut third = w.sign_in("pat");
    let mut admin = w.sign_in("admin");
    let page = w.browse(&mut here, "GET", "/auth/account/sessions", None);
    let token = form_token(&page.text());
    let form = format!("form_token={token}");
    let stranger = w.runtime.block_on(session_of(&w, "admin"));
    let path = format!("/auth/account/sessions/{}/end", stranger.session.unwrap());

    // Another user's session, and one that does not exist: not found.
    let refused = w.browse(&mut here, "POST", &path, Some(&form));
    assert_eq!(refused.status, 404, "{}", refused.text());
    let unknown = format!(
        "/auth/account/sessions/{}/end",
        openseat_types::id::SessionId::new()
    );
    assert_eq!(
        w.browse(&mut here, "POST", &unknown, Some(&form)).status,
        404
    );
    assert_eq!(
        w.browse(&mut admin, "GET", "/auth/account/sessions", None)
            .status,
        200
    );

    // A forged token, the token of another browser session of the same
    // person, and no token end nothing.
    let there_page = w
        .browse(&mut there, "GET", "/auth/account/sessions", None)
        .text();
    let other_token = form_token(&there_page);
    let end_there = own_end_action(&there_page);
    let alive = |jar: &mut Jar| w.browse(jar, "GET", "/auth/account/sessions", None).status;
    for (bad, status) in [
        ("form_token=forged".to_owned(), 403),
        (format!("form_token={other_token}"), 403),
        (String::new(), 422),
    ] {
        let out = w.browse(&mut here, "POST", &end_there, Some(&bad));
        assert_eq!(out.status, status, "{}", out.text());
        let out = w.browse(
            &mut here,
            "POST",
            "/auth/account/sessions/end-others",
            Some(&bad),
        );
        assert_eq!(out.status, status, "{}", out.text());
    }
    assert_eq!(alive(&mut there), 200);
    assert_eq!(alive(&mut third), 200);

    // End one other session.
    let out = w.browse(&mut here, "POST", &end_there, Some(&form));
    assert_eq!(out.status, 303, "{}", out.text());
    assert_eq!(alive(&mut there), 303);
    assert_eq!(alive(&mut third), 200);
    assert_eq!(alive(&mut here), 200);

    // End all the others: this one stays, and so do the API token and
    // the other person's session.
    let out = w.browse(
        &mut here,
        "POST",
        "/auth/account/sessions/end-others",
        Some(&form),
    );
    assert_eq!(out.status, 303, "{}", out.text());
    assert_eq!(alive(&mut here), 200);
    assert_eq!(alive(&mut third), 303);
    assert_eq!(alive(&mut admin), 200);
    assert_eq!(w.api("GET", "/api/v1/tokens", &w.pat, None).status, 200);

    // Ending this very session signs the browser out.
    let page = w
        .browse(&mut here, "GET", "/auth/account/sessions", None)
        .text();
    let own = own_end_action(&page);
    let out = w.browse(
        &mut here,
        "POST",
        &own,
        Some(&format!("form_token={}", form_token(&page))),
    );
    assert_eq!(out.status, 303);
    assert_eq!(alive(&mut here), 303);

    // It clears the cookies as the sign-out does: the session cookie is
    // emptied and the known-browser cookie is dealt with alike.
    let mut a = w.sign_in("pat");
    let mut b = w.sign_in("pat");
    let page = w
        .browse(&mut a, "GET", "/auth/account/sessions", None)
        .text();
    let ended = w.browse(
        &mut a,
        "POST",
        &own_end_action(&page),
        Some(&format!("form_token={}", form_token(&page))),
    );
    let plain = w.browse(&mut b, "POST", "/auth/signout", Some(""));
    let names = |r: &Reply| {
        let mut n: Vec<(String, bool)> = r
            .set_cookies()
            .into_iter()
            .map(|c| {
                let (name, value) = c.split_once('=').unwrap();
                (name.to_owned(), value.is_empty())
            })
            .collect();
        n.sort();
        n
    };
    assert_eq!(ended.status, 303);
    assert!(
        names(&ended)
            .iter()
            .any(|(n, empty)| n.contains("session") && *empty)
    );
    assert_eq!(names(&ended), names(&plain));
}

#[test]
fn ending_sessions_on_the_page_ends_unclaimed_approvals_and_keeps_connect_tokens() {
    use openseat_store::model::{DeviceCode, DeviceCodeId, DeviceCodeState, Token};
    use openseat_store::repo::{ProviderRepo, TokenRepo};
    use openseat_types::api::tokens::TokenForm;
    use openseat_types::id::TokenId;
    let w = World::start();
    let mut here = w.sign_in("pat");
    let _there = w.sign_in("pat");
    let (pat, admin, connect) = w.runtime.block_on(async {
        let pat = w
            .app
            .auth
            .authenticate_bearer(&w.pat, None)
            .await
            .unwrap()
            .user;
        let admin = w
            .app
            .auth
            .authenticate_bearer(&w.admin, None)
            .await
            .unwrap()
            .user;
        let now = w.clock.now();
        let mut ids = Vec::new();
        for (n, owner) in [(1, &pat), (2, &admin)] {
            let code = DeviceCode {
                id: DeviceCodeId::new(),
                created_at: now,
                updated_at: now,
                revision: 1,
                device_code_hash: format!("device-{n}"),
                user_code_hash: format!("user-{n}"),
                label: "laptop".to_owned(),
                client_addr: [192, 0, 2, 9].into(),
                client_net: "192.0.2.9".to_owned(),
                client_prefix: "192.0.2.0/24".to_owned(),
                scopes: vec!["read".to_owned()],
                user_id: None,
                state: DeviceCodeState::Pending,
                last_polled_at: None,
                decided_at: None,
                fresh: false,
                signed_in_at: None,
                expires_at: now + 600_000,
            };
            w.app.store.insert_device_code(&code).await.unwrap();
            w.app
                .store
                .decide_device_code(code.id, owner.id, Some(&code.scopes), None, now + 1)
                .await
                .unwrap()
                .unwrap();
            ids.push(code.id);
        }
        let connect = Token {
            id: TokenId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            user_id: pat.id,
            hash: "connect-hash".to_owned(),
            scopes: vec!["deploy".to_owned()],
            expires_at: now + 86_400_000,
            last_used_at: None,
            label: "rstudio".to_owned(),
            interactive: false,
            signed_in_at: None,
            form: TokenForm::Connect,
        };
        w.app.store.insert_token(&connect).await.unwrap();
        (ids[0], ids[1], connect.id)
    });
    let state = |id: DeviceCodeId| {
        w.runtime
            .block_on(w.app.store.device_code(id))
            .unwrap()
            .map(|c| c.state)
    };
    let token = form_token(
        &w.browse(&mut here, "GET", "/auth/account/sessions", None)
            .text(),
    );
    let out = w.browse(
        &mut here,
        "POST",
        "/auth/account/sessions/end-others",
        Some(&format!("form_token={token}")),
    );
    assert_eq!(out.status, 303);
    assert_eq!(state(pat), None);
    assert_eq!(state(admin), Some(DeviceCodeState::Approved));
    assert!(
        w.runtime
            .block_on(w.app.store.token(connect))
            .unwrap()
            .is_some()
    );
}

#[test]
fn the_account_page_offers_admin_by_what_the_account_holds() {
    let w = World::start();
    let role = w.api(
        "POST",
        "/api/v1/roles",
        &w.admin,
        Some(
            r#"{"kind":"server","name":"account-manager","description":"","reach":"*",
                "permissions":["server.spaces.create","server.users.read","server.users.manage"]}"#,
        ),
    );
    assert_eq!(role.status, 201, "{}", role.text());
    let made = w.api(
        "POST",
        "/api/v1/users",
        &w.admin,
        Some(r#"{"name":"mgr","role":"account-manager"}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    w.runtime.block_on(token_for(&w.app, "mgr", &otp, false));

    let mut jar = w.sign_in("mgr");
    let page = w
        .browse(&mut jar, "GET", "/auth/account/tokens", None)
        .text();
    assert!(page.contains("name=\"admin\""), "{page}");
    assert!(
        page.contains("id=\"entries\" name=\"entries\" maxlength=\"4300\""),
        "{page}"
    );
    let made = w.browse(
        &mut jar,
        "POST",
        "/auth/account/tokens",
        Some(&token_form("root", "admin=on", PASSWORD)),
    );
    assert_eq!(made.status, 201, "{}", made.text());

    // Entries join the boxes, and are listed as written, a role by name.
    let made = w.browse(
        &mut jar,
        "POST",
        "/auth/account/tokens",
        Some(&token_form(
            "narrow",
            "entries=server.users.read%2C+server-role%3Aaccount-manager",
            PASSWORD,
        )),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let entries = "server.users.read server-role:account-manager";
    assert!(made.text().contains(entries), "{}", made.text());
    let listed = w
        .browse(&mut jar, "GET", "/auth/account/tokens", None)
        .text();
    assert!(listed.contains(&format!("<dd>{entries}</dd>")), "{listed}");
    let refused = w.browse(
        &mut jar,
        "POST",
        "/auth/account/tokens",
        Some(&token_form("x", "entries=space.nope", PASSWORD)),
    );
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(refused.text().contains("space.nope"), "{}", refused.text());

    // A publisher holds no server permission but `server.spaces.create`.
    let mut jar = w.sign_in("pat");
    let page = w
        .browse(&mut jar, "GET", "/auth/account/tokens", None)
        .text();
    assert!(!page.contains("name=\"admin\""), "{page}");
    let posted = w.browse(
        &mut jar,
        "POST",
        "/auth/account/tokens",
        Some(&token_form("x", "admin=on", PASSWORD)),
    );
    assert_eq!(posted.status, 403, "{}", posted.text());
}
