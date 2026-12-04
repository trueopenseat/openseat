//! The proxy from end to end: a real HTTP server around the service, a
//! real client on a socket, and an instance on a Unix socket.

mod common;

use common::*;
use openseat_proxy::{ProxyConfig, WebSocketOptions};
use openseat_types::error::ErrorCode;
use openseat_types::id::UserId;
use openseat_types::ports::{SessionScope, SignPurpose, Signer};
use openseat_types::settings::Identity;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const SALES: &str = "sales.apps.example.com";
const CONTENT: &str = "__Host-openseat_content";
const ROUTE: &str = "__Host-openseat_route";
const STATE: &str = "__Host-openseat_state";

/// The value of a `Set-Cookie`, without its attributes.
fn cookie_value(set_cookie: &str) -> &str {
    set_cookie
        .split(';')
        .next()
        .and_then(|pair| pair.split_once('='))
        .map(|(_, value)| value)
        .unwrap()
}

// ---------------------------------------------------------------------------
// The content-session flow.

#[tokio::test]
async fn the_content_session_flow_completes_and_returns_to_the_page_asked_for() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let alice = UserId::new();
    hub.access.grants.lock().unwrap().insert((alice, space));
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));

    // A browser without a session is sent to the Hub host.
    let first = get(SALES, "/report?tab=2").browser().send(hub.addr).await;
    assert_eq!(first.status, 302);
    let location = first.header("location").unwrap();
    assert!(
        location.starts_with(&format!(
            "https://hub.example.com/auth/authorize?space={space}&state="
        )),
        "{location}"
    );
    let state_cookie = first.set_cookie(STATE).expect("a state cookie");
    assert!(
        state_cookie.ends_with("; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=600"),
        "{state_cookie}"
    );
    let state = cookie_value(state_cookie).to_owned();
    assert!(location.ends_with(&format!("state={state}")));
    assert_eq!(first.header("cache-control"), Some("no-store"));
    assert!(
        upstream.seen().is_empty(),
        "nothing is forwarded before sign-in"
    );
    assert_eq!(hub.slots.granted.load(Ordering::SeqCst), 0);

    // The Hub host sends the browser back with a code.
    let callback = get(
        SALES,
        &format!("/.openseat/callback?code={GOOD_CODE}&state={state}"),
    )
    .browser()
    .cookie(&format!("{STATE}={state}"))
    .send(hub.addr)
    .await;
    assert_eq!(callback.status, 302, "{}", callback.text());
    assert_eq!(callback.header("location"), Some("/report?tab=2"));
    assert_eq!(callback.header("referrer-policy"), Some("no-referrer"));
    let session_cookie = callback
        .set_cookie(CONTENT)
        .expect("a content-session cookie");
    assert!(
        session_cookie.ends_with("; HttpOnly; Secure; SameSite=Lax; Path=/"),
        "{session_cookie}"
    );
    let cleared = callback
        .set_cookie(STATE)
        .expect("the state cookie is cleared");
    assert!(cleared.starts_with(&format!("{STATE}=;")) && cleared.ends_with("Max-Age=0"));
    assert!(
        upstream.seen().is_empty(),
        "the callback is never forwarded"
    );

    // With the cookie the page is served, as alice.
    let session = cookie_value(session_cookie);
    let page = get(SALES, "/report?tab=2")
        .browser()
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(page.status, 200);
    assert_eq!(page.text(), "hello from a");
    let seen = upstream.last();
    assert_eq!(seen.request_line(), "GET /report?tab=2 HTTP/1.1");
    assert_eq!(seen.header("x-openseat-user").as_deref(), Some("alice"));

    // The code and the state were for one use.
    let again = get(
        SALES,
        &format!("/.openseat/callback?code={GOOD_CODE}&state={state}"),
    )
    .browser()
    .cookie(&format!("{STATE}={state}"))
    .send(hub.addr)
    .await;
    // No page is shown at the address with the code: the browser is sent
    // to one that says the sign-in did not complete.
    assert_eq!(again.status, 302);
    assert_eq!(again.header("location"), Some("/.openseat/refused"));
    assert!(again.set_cookie(CONTENT).is_none());
    assert!(!again.text().contains(GOOD_CODE));
    let told = get(SALES, "/.openseat/refused")
        .browser()
        .send(hub.addr)
        .await;
    assert_eq!(told.status, 403);
    assert!(told.text().contains("Access denied"));
    assert!(told.text().contains("did not complete"));
    assert!(
        upstream.seen().len() == 1,
        "neither address reached the application"
    );
}

#[tokio::test]
async fn a_callback_whose_state_does_not_match_the_cookie_is_refused() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let alice = UserId::new();
    hub.access.grants.lock().unwrap().insert((alice, space));
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));

    let begin = |addr| async move {
        let reply = get(SALES, "/").browser().send(addr).await;
        cookie_value(reply.set_cookie(STATE).unwrap()).to_owned()
    };
    let victim_state = begin(hub.addr).await;
    let attacker_state = begin(hub.addr).await;
    assert_ne!(victim_state, attacker_state);

    // An attacker's link: their own state and code, in the victim's
    // browser, which holds the victim's state cookie.
    let cases = [
        (
            format!("code={GOOD_CODE}&state={attacker_state}"),
            Some(format!("{STATE}={victim_state}")),
        ),
        // No state cookie at all.
        (format!("code={GOOD_CODE}&state={attacker_state}"), None),
        // The state missing from the query, or given twice.
        (
            format!("code={GOOD_CODE}"),
            Some(format!("{STATE}={victim_state}")),
        ),
        (
            format!("code={GOOD_CODE}&state={victim_state}&state={attacker_state}"),
            Some(format!("{STATE}={victim_state}")),
        ),
        // The cookie given twice.
        (
            format!("code={GOOD_CODE}&state={victim_state}"),
            Some(format!("{STATE}={victim_state}; {STATE}={attacker_state}")),
        ),
        // No code, and a wrong code.
        (
            format!("state={victim_state}"),
            Some(format!("{STATE}={victim_state}")),
        ),
    ];
    for (query, cookie) in cases {
        let mut call = get(SALES, &format!("/.openseat/callback?{query}")).browser();
        if let Some(cookie) = &cookie {
            call = call.cookie(cookie);
        }
        let reply = call.send(hub.addr).await;
        // Never a page at the address that carries the code.
        assert_eq!(reply.status, 302, "{query} with {cookie:?}");
        assert_eq!(
            reply.header("location"),
            Some("/.openseat/refused"),
            "{query}"
        );
        assert!(reply.text().is_empty(), "{query}");
        assert!(reply.set_cookie(CONTENT).is_none(), "{query}");
        let cleared = reply
            .set_cookie(STATE)
            .expect("the state cookie is cleared");
        assert!(cleared.ends_with("Max-Age=0"), "{cleared}");
    }
    // Neither flow was completed. Every code that came was presented to
    // the decider all the same, with a state that fits no code: a code
    // that was once in an address is used up, whatever came with it.
    assert_eq!(hub.access.flows.lock().unwrap().len(), 2);
    assert_eq!(
        *hub.access.presented.lock().unwrap(),
        vec![(GOOD_CODE.to_owned(), String::new()); 5]
    );

    let wrong_code = get(
        SALES,
        &format!("/.openseat/callback?code=bad&state={victim_state}"),
    )
    .cookie(&format!("{STATE}={victim_state}"))
    .send(hub.addr)
    .await;
    assert_eq!(wrong_code.status, 302);
    assert_eq!(wrong_code.header("location"), Some("/.openseat/refused"));
    let told = get(SALES, "/.openseat/refused").send(hub.addr).await;
    assert_eq!(told.status, 403);
    assert_eq!(told.json()["code"], "auth.forbidden");
    assert!(upstream.seen().is_empty());
}

#[tokio::test]
async fn the_reserved_path_is_never_forwarded() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    for (method, target) in [
        ("GET", "/.openseat"),
        ("GET", "/.openseat/"),
        ("GET", "/.openseat/other"),
        ("POST", "/.openseat/callback?code=x&state=y"),
        ("GET", "/.openseat/callback/extra"),
    ] {
        let reply = call(method, SALES, target).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{method} {target}");
        assert_eq!(reply.json()["code"], "request.not_found");
    }
    assert!(upstream.seen().is_empty());
    // A path that only looks similar belongs to the application.
    let reply = get(SALES, "/.openseatx").send(hub.addr).await;
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn a_path_that_begins_with_two_slashes_is_never_forwarded() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    // An application that adds a slash by redirect would send a browser
    // to another host.
    for path in ["//evil.example/x", "//"] {
        let reply = get(SALES, path).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{path}");
    }
    assert!(upstream.seen().is_empty());
    assert_eq!(get(SALES, "/a//b").send(hub.addr).await.status, 200);
}

#[tokio::test]
async fn sign_in_is_not_started_over_plain_http_where_no_cookie_can_be_set() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let hub = serve(
        StubSlots::always(&upstream.socket),
        ProxyConfig::new(DOMAIN),
        false,
        dir,
    )
    .await;
    hub.resolver.add("sales");
    let reply = get(SALES, "/").browser().send(hub.addr).await;
    assert_eq!(reply.status, 400);
    assert!(reply.text().contains("needs HTTPS"), "{}", reply.text());
    assert!(reply.headers("set-cookie").is_empty());

    // With `allow_insecure_cookies` the flow runs with unprefixed cookies.
    let dir = tempfile::tempdir().unwrap();
    let mut config = ProxyConfig::new(DOMAIN);
    config.allow_insecure_cookies = true;
    let hub = serve(StubSlots::always(&upstream.socket), config, false, dir).await;
    hub.resolver.add("sales");
    let reply = get(SALES, "/").browser().send(hub.addr).await;
    assert_eq!(reply.status, 302);
    let cookie = reply.set_cookie("openseat_state").unwrap();
    assert!(!cookie.contains("Secure"), "{cookie}");
}

// ---------------------------------------------------------------------------
// The identity boundary.

#[tokio::test]
async fn an_instance_never_sees_hub_cookies_tokens_or_forged_identity() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let (alice, session) = hub.access.signed_in("alice", space);
    let token = hub.access.token_for(alice, "alice");

    let reply = call("POST", SALES, "/api/items?x=1")
        .header(
            "Cookie",
            &format!(
                "theme=dark; __Host-openseat_session=hub-session; {CONTENT}={session}; \
                 {ROUTE}=route-value; {STATE}=state-value; openseat_session=bare; lang=en"
            ),
        )
        .header("Authorization", &format!("Bearer {token}"))
        .header("X-OpenSeat-User", "mallory")
        .header("X-OpenSeat-Groups", "admins")
        .header("X-OpenSeat-Identity", "forged")
        .header("x-openseat-anything", "forged")
        .header("RStudio-Connect-Credentials", "{\"user\":\"mallory\"}")
        .header("Posit-Connect-Credentials", "{\"user\":\"mallory\"}")
        .header("Shiny-Server-Credentials", "{\"user\":\"mallory\"}")
        .header("X-Forwarded-For", "6.6.6.6")
        .header("X-Forwarded-Proto", "gopher")
        .header("X-Forwarded-Host", "evil.example.net")
        .header("X-Real-IP", "6.6.6.6")
        .header("Forwarded", "for=6.6.6.6")
        .header("X-Custom", "kept")
        .header("Proxy-Authorization", "Basic abc")
        .header("Keep-Alive", "timeout=5")
        .header("TE", "trailers")
        .body(b"{\"a\":1}")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.text(), "a got {\"a\":1}");

    let seen = upstream.last();
    let head = seen.head.to_ascii_lowercase();
    for secret in [
        "hub-session",
        session.as_str(),
        "route-value",
        "state-value",
        "openseat_session",
        "openseat_content",
        "openseat_route",
        "openseat_state",
        token.as_str(),
        "mallory",
        "admins",
        "forged",
        "6.6.6.6",
        "gopher",
        "evil.example.net",
        "proxy-authorization",
        "keep-alive",
        "\nte:",
    ] {
        assert!(
            !head.contains(&secret.to_ascii_lowercase()),
            "{secret} in:\n{}",
            seen.head
        );
    }
    assert_eq!(
        seen.header("cookie").as_deref(),
        Some("theme=dark; lang=en")
    );
    assert_eq!(seen.header("authorization"), None);
    assert_eq!(seen.header("x-custom").as_deref(), Some("kept"));
    assert_eq!(seen.request_line(), "POST /api/items?x=1 HTTP/1.1");
    assert_eq!(seen.header("host").as_deref(), Some(SALES));

    // What the Hub says instead.
    assert_eq!(seen.header("x-openseat-user").as_deref(), Some("alice"));
    assert_eq!(
        seen.header("x-openseat-groups").as_deref(),
        Some("data-science,finance")
    );
    assert_eq!(seen.header("x-forwarded-for").as_deref(), Some("127.0.0.1"));
    assert_eq!(seen.header("x-forwarded-proto").as_deref(), Some("https"));
    assert_eq!(seen.header("x-forwarded-host").as_deref(), Some(SALES));
    assert_eq!(
        seen.header("x-openseat-request-id").as_deref(),
        reply.header("x-openseat-request-id")
    );

    // The identity token is signed for identity and names the viewer, the
    // space and the content session.
    let identity = seen.header("x-openseat-identity").unwrap();
    assert_eq!(TestSigner.verify(SignPurpose::Routing, &identity), None);
    let claims: serde_json::Value =
        serde_json::from_slice(&TestSigner.verify(SignPurpose::Identity, &identity).unwrap())
            .unwrap();
    assert_eq!(claims["user"], "alice");
    assert_eq!(claims["user_id"], alice.to_string());
    assert_eq!(claims["space_id"], space.to_string());
    assert_eq!(
        claims["groups"],
        serde_json::json!(["data-science", "finance"])
    );
    let viewer = hub.access.sessions.lock().unwrap()[&session].clone();
    assert_eq!(
        claims["content_session"],
        viewer.content_session().unwrap().to_string()
    );
}

#[tokio::test]
async fn an_api_client_reaches_a_space_with_a_hub_token_which_is_not_passed_on() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let bob = UserId::new();
    hub.access.grants.lock().unwrap().insert((bob, space));
    let token = hub.access.token_for(bob, "bob");

    let reply = get(SALES, "/data")
        .header("Authorization", &format!("Bearer {token}"))
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    let seen = upstream.last();
    assert_eq!(seen.header("authorization"), None);
    assert_eq!(seen.header("x-openseat-user").as_deref(), Some("bob"));
    let identity = seen.header("x-openseat-identity").unwrap();
    let claims: serde_json::Value =
        serde_json::from_slice(&TestSigner.verify(SignPurpose::Identity, &identity).unwrap())
            .unwrap();
    assert_eq!(claims["content_session"], serde_json::Value::Null);

    // An unknown token opens nothing, and is not passed on either: it
    // looks like a Hub token.
    let reply = get(SALES, "/data")
        .header("Authorization", "Bearer ost_unknown")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 401);
    assert_eq!(reply.json()["code"], "auth.invalid_credentials");
    assert_eq!(reply.header("www-authenticate"), Some("Bearer"));
    assert_eq!(upstream.seen().len(), 1);

    // Without any credential, a client that is not a browser gets `401`
    // and no redirect.
    let reply = get(SALES, "/data").send(hub.addr).await;
    assert_eq!(reply.status, 401);
    assert!(reply.header("location").is_none());
    let reply = call("POST", SALES, "/data")
        .browser()
        .body(b"x")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 401, "a POST is not redirected");
}

#[tokio::test]
async fn a_public_space_is_served_to_anyone_without_identity_headers() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);

    let reply = get(SALES, "/").browser().send(hub.addr).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "hello from a");
    let seen = upstream.last();
    assert_eq!(seen.header("x-openseat-user"), None);
    assert_eq!(seen.header("x-openseat-groups"), None);
    assert_eq!(seen.header("x-openseat-identity"), None);
    let wanted = hub.slots.last_request();
    assert_eq!(wanted.user, None);
    assert!(wanted.page);
    assert_eq!(wanted.client.as_deref(), Some("127.0.0.1"));

    // An application's own `Authorization` scheme is its own business.
    let reply = get(SALES, "/")
        .header("Authorization", "Basic dXNlcjpwYXNz")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        upstream.last().header("authorization").as_deref(),
        Some("Basic dXNlcjpwYXNz")
    );
    assert!(!hub.slots.last_request().page);

    // A signed-in viewer of a public space is still named.
    let (_, session) = hub.access.signed_in("carol", space);
    get(SALES, "/")
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(
        upstream.last().header("x-openseat-user").as_deref(),
        Some("carol")
    );
}

/// With `identity = "start"` the user and groups headers are left out,
/// but the signed identity token is sent (stage 2b §5, M5 of the second
/// review).
#[tokio::test]
async fn an_instance_started_for_a_user_gets_the_identity_token_but_no_user_headers() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver
        .change("sales", |r| r.identity = Identity::Start);
    let (_, session) = hub.access.signed_in("alice", space);
    let reply = get(SALES, "/")
        .cookie(&format!("{CONTENT}={session}"))
        .header("X-OpenSeat-User", "mallory")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(upstream.last().header("x-openseat-user"), None);
    assert_eq!(upstream.last().header("x-openseat-groups"), None);
    let token = upstream.last().header("x-openseat-identity");
    assert!(token.as_deref().is_some_and(|t| !t.is_empty()), "{token:?}");
}

#[tokio::test]
async fn an_application_cannot_set_hub_cookies_or_cookies_for_the_whole_domain() {
    let (hub, _upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let reply = get(SALES, "/cookies").send(hub.addr).await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.headers("set-cookie"),
        ["app=1; Path=/; HttpOnly", "plain=2"]
    );
    let id = reply.header("x-openseat-request-id").unwrap();
    assert_ne!(id, "forged");
    assert!(reply.header("x-openseat-user").is_none());
    assert!(reply.header("x-private").is_none());
    assert!(reply.header("keep-alive").is_none());
    assert_eq!(reply.header("x-app"), Some("kept"));
}

#[tokio::test]
async fn a_session_of_one_space_does_not_open_another() {
    let (hub, upstream) = hub().await;
    let sales = hub.resolver.add("sales");
    let hr = hub.resolver.add("hr");
    let (alice, session) = hub.access.signed_in("alice", sales);
    hub.access.grants.lock().unwrap().insert((alice, hr));
    // There it is no session: the browser is sent to sign in for `hr`.
    let reply = get("hr.apps.example.com", "/")
        .browser()
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 302);
    assert!(reply.set_cookie("__Host-openseat_state").is_some());
    assert!(upstream.seen().is_empty());
}

// ---------------------------------------------------------------------------
// Pages and JSON.

#[tokio::test]
async fn a_viewer_without_access_gets_the_denied_page_or_json_by_accept() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let mallory = UserId::new();
    let session = hub.access.session_for(mallory, "mallory", space);

    let page = get(SALES, "/")
        .browser()
        .cookie(&format!("{CONTENT}={session}"))
        .header("X-OpenSeat-Request-Id", "req-42")
        .send(hub.addr)
        .await;
    assert_eq!(page.status, 403);
    assert!(
        page.header("content-type")
            .unwrap()
            .starts_with("text/html")
    );
    let html = page.text();
    assert!(
        html.contains("Access denied") && html.contains("sales"),
        "{html}"
    );
    assert!(html.contains("Request req-42"), "{html}");
    assert_eq!(page.header("x-openseat-request-id"), Some("req-42"));
    let csp = page.header("content-security-policy").unwrap();
    assert!(csp.contains("default-src 'none'") && csp.contains("script-src 'none'"));
    assert_eq!(page.header("x-frame-options"), Some("DENY"));
    assert!(
        page.header("location").is_none(),
        "a signed-in viewer is not redirected"
    );

    let api = get(SALES, "/")
        .header("Accept", "application/json")
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(api.status, 403);
    assert_eq!(api.header("content-type"), Some("application/json"));
    let body = api.json();
    assert_eq!(body["code"], "auth.forbidden");
    assert_eq!(body["fault"], "caller");
    assert_eq!(
        body["request_id"],
        api.header("x-openseat-request-id").unwrap()
    );
    assert!(upstream.seen().is_empty());
    assert_eq!(hub.slots.granted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn request_data_in_a_page_is_escaped() {
    let (hub, _upstream) = hub().await;
    // An unknown space: the page cannot name it, and the hostile request
    // id is replaced, not shown.
    let reply = get(
        "nosuch.apps.example.com",
        "/?q=%3Cscript%3Ealert(1)%3C/script%3E",
    )
    .browser()
    .header("X-OpenSeat-Request-Id", "<script>alert(2)</script>")
    .send(hub.addr)
    .await;
    assert_eq!(reply.status, 404);
    let html = reply.text();
    assert!(!html.contains("alert("), "{html}");
    assert!(!reply.header("x-openseat-request-id").unwrap().contains('<'));
}

#[tokio::test]
async fn a_browser_gets_the_starting_page_while_an_instance_starts() {
    let dir = tempfile::tempdir().unwrap();
    let hub = serve(
        StubSlots::new(|_| Plan::Wait),
        ProxyConfig::new(DOMAIN),
        true,
        dir,
    )
    .await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);

    let reply = get(SALES, "/").browser().send(hub.addr).await;
    assert_eq!(reply.status, 503);
    assert_eq!(reply.header("retry-after"), Some("2"));
    let html = reply.text();
    assert!(html.contains("<h1>Starting</h1>"), "{html}");
    assert!(html.contains("data-retry=\"2\"") && html.contains("location.reload()"));
    let csp = reply.header("content-security-policy").unwrap();
    assert!(
        csp.contains("script-src 'sha256-") && !csp.contains("unsafe"),
        "{csp}"
    );
    assert!(hub.slots.last_request().page);
    assert_eq!(hub.slots.held(), 0);
}

#[tokio::test]
async fn a_space_at_capacity_answers_503_with_retry_after() {
    let dir = tempfile::tempdir().unwrap();
    let hub = serve(
        StubSlots::new(|_| Plan::Refuse(ErrorCode::SpaceAtCapacity)),
        ProxyConfig::new(DOMAIN),
        true,
        dir,
    )
    .await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);

    let page = get(SALES, "/").browser().send(hub.addr).await;
    assert_eq!(page.status, 503);
    assert_eq!(page.header("retry-after"), Some("10"));
    assert!(page.text().contains("<h1>At capacity</h1>"));
    assert!(!page.text().contains("<script"));

    let api = get(SALES, "/").send(hub.addr).await;
    assert_eq!(api.status, 503);
    assert_eq!(api.header("retry-after"), Some("10"));
    assert_eq!(api.json()["code"], "space.at_capacity");
    assert_eq!(api.json()["fault"], "operator");
}

#[tokio::test]
async fn other_refusals_of_the_dispatcher_keep_their_code_and_status() {
    for (code, status, retry) in [
        (ErrorCode::SpaceNotDeployed, 404, false),
        (ErrorCode::SpaceCrashLoop, 503, true),
        (ErrorCode::NodeAtCapacity, 503, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let hub = serve(
            StubSlots::new(move |_| Plan::Refuse(code)),
            ProxyConfig::new(DOMAIN),
            true,
            dir,
        )
        .await;
        let space = hub.resolver.add("sales");
        hub.access.public.lock().unwrap().insert(space);
        let api = get(SALES, "/").send(hub.addr).await;
        assert_eq!(api.status, status, "{code}");
        assert_eq!(api.json()["code"], code.as_str());
        assert_eq!(api.header("retry-after").is_some(), retry, "{code}");
        let page = get(SALES, "/").browser().send(hub.addr).await;
        assert_eq!(page.status, status, "{code}");
        let heading = if code == ErrorCode::NodeAtCapacity {
            "At capacity"
        } else {
            "Something went wrong"
        };
        assert!(page.text().contains(heading), "{code}: {}", page.text());
    }
}

#[tokio::test]
async fn an_access_decision_that_cannot_be_trusted_answers_503_except_for_public_spaces() {
    let (hub, upstream) = hub().await;
    let private = hub.resolver.add("sales");
    let public = hub.resolver.add("open");
    hub.access.public.lock().unwrap().insert(public);
    let (_, session) = hub.access.signed_in("alice", private);
    hub.access.stale.store(true, Ordering::SeqCst);

    let api = get(SALES, "/")
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(api.status, 503);
    assert_eq!(api.json()["code"], "storage.database_unavailable");
    assert!(api.header("retry-after").is_some());
    // A browser is not sent into a sign-in that cannot work.
    let page = get(SALES, "/").browser().send(hub.addr).await;
    assert_eq!(page.status, 503);
    assert!(page.header("location").is_none());
    assert!(page.text().contains("Something went wrong"));
    assert!(upstream.seen().is_empty());

    let reply = get("open.apps.example.com", "/").send(hub.addr).await;
    assert_eq!(reply.status, 200);

    // A space that cannot be looked up is unavailable too.
    hub.resolver.down.store(true, Ordering::SeqCst);
    let reply = get("open.apps.example.com", "/").send(hub.addr).await;
    assert_eq!(reply.status, 503);
    assert_eq!(reply.json()["code"], "storage.database_unavailable");
}

#[tokio::test]
async fn hosts_that_are_not_spaces_are_refused() {
    let (hub, upstream) = hub().await;
    hub.resolver.add("sales");
    for host in [
        "hub.example.com",
        "apps.example.com",
        "a.b.apps.example.com",
        "127.0.0.1",
    ] {
        let reply = get(host, "/").send(hub.addr).await;
        assert_eq!(reply.status, 421, "{host}");
    }
    for host in ["nosuch.apps.example.com", "9lives.apps.example.com"] {
        let reply = get(host, "/").send(hub.addr).await;
        assert_eq!(reply.status, 404, "{host}");
        assert_eq!(reply.json()["code"], "request.not_found");
    }
    // Two hosts, or none, is no host.
    let two = send_raw(
        hub.addr,
        b"GET / HTTP/1.1\r\nHost: sales.apps.example.com\r\nHost: hr.apps.example.com\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(parse_reply(&two).status, 400);
    let none = send_raw(hub.addr, b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n").await;
    assert_eq!(parse_reply(&none).status, 400);
    assert!(upstream.seen().is_empty());
}

#[tokio::test]
async fn case_port_and_trailing_dot_of_the_host_do_not_matter() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    for host in [
        "SALES.Apps.Example.Com",
        "sales.apps.example.com:8443",
        "sales.apps.example.com.",
    ] {
        let reply = get(host, "/").send(hub.addr).await;
        assert_eq!(reply.status, 200, "{host}");
    }
    assert_eq!(upstream.seen().len(), 3);
}

// ---------------------------------------------------------------------------
// Routing.

#[tokio::test]
async fn a_session_stays_on_its_instance_by_the_routing_cookie() {
    let dir = tempfile::tempdir().unwrap();
    let a = Upstream::start(dir.path(), "a");
    let b = Upstream::start(dir.path(), "b");
    let (socket_a, socket_b) = (a.socket.clone(), b.socket.clone());
    // New sessions go to `a` first, then to `b`; a request with a routing
    // value goes where the value says.
    let mut new_sessions = 0;
    let slots = StubSlots::new(move |request| match request.routing.as_deref() {
        Some("to-a") => Plan::Grant {
            socket: socket_a.clone(),
            routing: None,
        },
        Some("to-b") => Plan::Grant {
            socket: socket_b.clone(),
            routing: None,
        },
        _ => {
            new_sessions += 1;
            if new_sessions == 1 {
                Plan::Grant {
                    socket: socket_a.clone(),
                    routing: Some("to-a".to_owned()),
                }
            } else {
                Plan::Grant {
                    socket: socket_b.clone(),
                    routing: Some("to-b".to_owned()),
                }
            }
        }
    });
    let hub = serve(slots, ProxyConfig::new(DOMAIN), true, dir).await;
    let space = hub.resolver.add("sales");
    let (alice, session_a) = hub.access.signed_in("alice", space);
    let session_b = hub.access.session_for(alice, "alice", space);

    let first = get(SALES, "/")
        .cookie(&format!("{CONTENT}={session_a}"))
        .send(hub.addr)
        .await;
    assert_eq!(first.text(), "hello from a");
    let cookie = first.set_cookie(ROUTE).expect("a routing cookie");
    assert_eq!(
        cookie,
        "__Host-openseat_route=to-a; HttpOnly; Secure; SameSite=Lax; Path=/"
    );
    let wanted = hub.slots.last_request();
    assert_eq!(wanted.user, Some(alice));
    let viewer = hub.access.sessions.lock().unwrap()[&session_a].clone();
    assert_eq!(wanted.content_session, viewer.content_session());

    let second = get(SALES, "/")
        .cookie(&format!("{CONTENT}={session_b}"))
        .send(hub.addr)
        .await;
    assert_eq!(second.text(), "hello from b");

    // Later requests carry the cookie and reach the same instance; the
    // cookie is not set again, and the instance does not see it.
    for _ in 0..3 {
        let reply = get(SALES, "/again")
            .cookie(&format!("{CONTENT}={session_a}; {ROUTE}=to-a"))
            .send(hub.addr)
            .await;
        assert_eq!(reply.text(), "hello from a");
        assert!(reply.set_cookie(ROUTE).is_none());
        let reply = get(SALES, "/again")
            .cookie(&format!("{ROUTE}=to-b; {CONTENT}={session_b}"))
            .send(hub.addr)
            .await;
        assert_eq!(reply.text(), "hello from b");
    }
    assert_eq!(hub.slots.last_request().routing.as_deref(), Some("to-b"));
    assert_eq!(a.seen().len(), 4);
    assert_eq!(b.seen().len(), 4);
    assert!(a.seen().iter().all(|s| s.header("cookie").is_none()));
    assert_eq!(hub.slots.held(), 0);
}

// ---------------------------------------------------------------------------
// Origins.

#[tokio::test]
async fn a_state_changing_request_from_another_origin_is_refused() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.change("sales", |r| {
        r.allowed_origins = vec!["https://tools.example.com".to_owned()]
    });
    hub.access.public.lock().unwrap().insert(space);

    for origin in [
        "https://hr.apps.example.com",
        "https://hub.example.com",
        "http://sales.apps.example.com",
        "https://sales.apps.example.com:8443",
        "https://evil.example.net",
        "null",
    ] {
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let reply = call(method, SALES, "/items")
                .header("Origin", origin)
                .body(b"x")
                .send(hub.addr)
                .await;
            assert_eq!(reply.status, 403, "{method} from {origin}");
            assert_eq!(reply.json()["code"], "auth.origin_refused");
        }
    }
    assert!(upstream.seen().is_empty());
    assert_eq!(hub.slots.granted.load(Ordering::SeqCst), 0);

    // Its own origin, a listed one, and no origin at all pass. So does a
    // `GET` from anywhere.
    for origin in [
        Some("https://sales.apps.example.com"),
        Some("https://SALES.apps.example.com:443"),
        Some("https://tools.example.com"),
        None,
    ] {
        let mut request = call("POST", SALES, "/items").body(b"x");
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        assert_eq!(request.send(hub.addr).await.status, 200, "{origin:?}");
    }
    let reply = get(SALES, "/")
        .header("Origin", "https://evil.example.net")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
}

// ---------------------------------------------------------------------------
// WebSockets.

fn ws_request(host: &str, path: &str, extra: &str) -> String {
    format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{extra}\r\n"
    )
}

/// Opens a WebSocket through the proxy. Returns the stream after the
/// response head, and the head.
async fn ws_connect(hub: &Hub, host: &str, path: &str, extra: &str) -> (TcpStream, String) {
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    stream
        .write_all(ws_request(host, path, extra).as_bytes())
        .await
        .unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte))
            .await
            .expect("a response head")
            .unwrap();
        assert_eq!(n, 1, "closed after {:?}", String::from_utf8_lossy(&head));
        head.push(byte[0]);
    }
    (stream, String::from_utf8(head).unwrap())
}

#[tokio::test]
async fn a_websocket_is_echoed_through_the_proxy_and_holds_its_slot_while_open() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let (_, session) = hub.access.signed_in("alice", space);

    let extra = format!(
        "Cookie: {CONTENT}={session}; app=1\r\nOrigin: https://sales.apps.example.com\r\n\
         X-OpenSeat-User: mallory\r\nSec-WebSocket-Protocol: chat\r\n"
    );
    let (mut ws, head) = ws_connect(&hub, SALES, "/ws?x=1", &extra).await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("upgrade: websocket") && lower.contains("connection: upgrade"));
    assert!(lower.contains("sec-websocket-accept: test-accept"));
    assert!(lower.contains("x-openseat-request-id: "));

    // The instance got a WebSocket request, rewritten like any other.
    let seen = upstream.last();
    assert_eq!(seen.request_line(), "GET /ws?x=1 HTTP/1.1");
    assert_eq!(seen.header("upgrade").as_deref(), Some("websocket"));
    assert_eq!(seen.header("connection").as_deref(), Some("Upgrade"));
    assert_eq!(seen.header("sec-websocket-version").as_deref(), Some("13"));
    assert_eq!(
        seen.header("sec-websocket-protocol").as_deref(),
        Some("chat")
    );
    assert_eq!(seen.header("cookie").as_deref(), Some("app=1"));
    assert_eq!(seen.header("x-openseat-user").as_deref(), Some("alice"));
    assert!(hub.slots.last_request().websocket);
    assert!(!hub.slots.last_request().page);

    // Text, binary, and a frame larger than one read.
    let big = vec![0x89u8; 100_000];
    for (opcode, payload) in [(1u8, b"hello".as_slice()), (2, &[0, 1, 2, 255]), (2, &big)] {
        ws.write_all(&frame(opcode, payload, true)).await.unwrap();
        let (got_opcode, got) = read_frame(&mut ws).await.unwrap();
        assert_eq!(got_opcode, opcode);
        assert_eq!(got, payload);
    }
    assert_eq!(
        hub.slots.held(),
        1,
        "the slot is held while the socket is open"
    );
    assert!(hub.slots.activity.load(Ordering::SeqCst) >= 1);

    // Closing: the close frame goes through, comes back, and the slot is
    // given back.
    ws.write_all(&frame(8, &[0x03, 0xe8], true)).await.unwrap();
    let (opcode, payload) = read_frame(&mut ws).await.unwrap();
    assert_eq!((opcode, payload.as_slice()), (8, [0x03, 0xe8].as_slice()));
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), ws.read_to_end(&mut rest))
        .await
        .expect("the proxy closes the connection")
        .unwrap();
    eventually("the slot is released", || hub.slots.held() == 0).await;
    eventually("the instance's connection is closed", || {
        upstream.open.load(Ordering::SeqCst) == 0
    })
    .await;
}

#[tokio::test]
async fn a_client_that_drops_its_websocket_releases_the_slot() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let (mut ws, head) = ws_connect(&hub, SALES, "/ws", "").await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    ws.write_all(&frame(1, b"x", true)).await.unwrap();
    read_frame(&mut ws).await.unwrap();
    assert_eq!(hub.slots.held(), 1);
    drop(ws);
    eventually("the slot is released", || hub.slots.held() == 0).await;
    eventually("the instance's connection is closed", || {
        upstream.open.load(Ordering::SeqCst) == 0
    })
    .await;
}

#[tokio::test]
async fn a_websocket_from_another_origin_is_refused_with_403() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let (_, session) = hub.access.signed_in("alice", space);
    for origin in [
        "https://hr.apps.example.com",
        "https://hub.example.com",
        "null",
    ] {
        let extra = format!("Cookie: {CONTENT}={session}\r\nOrigin: {origin}\r\n");
        let (_ws, head) = ws_connect(&hub, SALES, "/ws", &extra).await;
        assert!(head.starts_with("HTTP/1.1 403 "), "{origin}: {head}");
    }
    assert!(upstream.seen().is_empty());
    assert_eq!(hub.slots.granted.load(Ordering::SeqCst), 0);
    assert_eq!(hub.slots.held(), 0);
}

#[tokio::test]
async fn an_instance_that_declines_the_upgrade_answers_as_usual() {
    let (hub, _upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    stream
        .write_all(ws_request(SALES, "/no-ws", "").as_bytes())
        .await
        .unwrap();
    let mut raw = vec![0u8; 4096];
    let mut got = Vec::new();
    while !got.ends_with(b"no ws") {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut raw))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        got.extend_from_slice(&raw[..n]);
    }
    assert_eq!(parse_reply(&got).status, 400);
    eventually("the slot is released", || hub.slots.held() == 0).await;
}

#[tokio::test]
async fn the_proxy_pings_an_open_websocket_and_closes_one_that_goes_silent() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let mut config = ProxyConfig::new(DOMAIN);
    config.websocket = WebSocketOptions {
        ping_interval: Duration::from_millis(100),
        idle_timeout: Duration::from_millis(450),
    };
    let hub = serve(StubSlots::always(&upstream.socket), config, true, dir).await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);

    // A client that answers pings stays connected well past the idle
    // time, and its pongs reach the instance.
    let (mut ws, head) = ws_connect(&hub, SALES, "/ws", "").await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    let started = Instant::now();
    let mut pings = 0;
    while started.elapsed() < Duration::from_millis(1000) {
        let (opcode, payload) = read_frame(&mut ws).await.unwrap();
        assert_eq!(opcode, 9, "only pings arrive");
        ws.write_all(&frame(0xA, &payload, true)).await.unwrap();
        pings += 1;
    }
    assert!(pings >= 5, "{pings} pings in a second");
    assert_eq!(hub.slots.held(), 1);
    eventually("pongs reach the instance", || {
        upstream.pongs.load(Ordering::SeqCst) >= 5
    })
    .await;
    // Data still flows between pings.
    ws.write_all(&frame(1, b"still here", true)).await.unwrap();
    loop {
        let (opcode, payload) = read_frame(&mut ws).await.unwrap();
        if opcode == 1 {
            assert_eq!(payload, b"still here");
            break;
        }
    }

    // Now the client stops answering: the proxy closes the connection
    // and the slot is free again.
    let silent_since = Instant::now();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), ws.read_to_end(&mut rest))
        .await
        .expect("the proxy closes a silent connection")
        .unwrap();
    assert!(silent_since.elapsed() >= Duration::from_millis(300));
    eventually("the slot is released", || hub.slots.held() == 0).await;
}

// ---------------------------------------------------------------------------
// Failures of the instance.

async fn failing_hub(timeout: Duration) -> (Hub, Upstream) {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver
        .change("sales", |r| r.request_timeout = timeout);
    hub.access.public.lock().unwrap().insert(space);
    (hub, upstream)
}

#[tokio::test]
async fn a_slow_instance_hits_the_request_timeout() {
    let (hub, _upstream) = failing_hub(Duration::from_millis(300)).await;
    let started = Instant::now();
    let api = get(SALES, "/slow").send(hub.addr).await;
    let took = started.elapsed();
    assert_eq!(api.status, 504);
    assert_eq!(api.json()["code"], "instance.lost");
    assert!(
        api.json()["message"]
            .as_str()
            .unwrap()
            .contains("request_timeout")
    );
    assert!(
        took >= Duration::from_millis(300) && took < Duration::from_secs(3),
        "{took:?}"
    );
    eventually("the slot is released", || hub.slots.held() == 0).await;

    let page = get(SALES, "/slow").browser().send(hub.addr).await;
    assert_eq!(page.status, 504);
    assert!(page.text().contains("Something went wrong"));
    assert!(
        page.text()
            .contains(page.header("x-openseat-request-id").unwrap())
    );
}

#[tokio::test]
async fn a_response_body_that_stalls_past_the_timeout_is_cut_off() {
    let (hub, upstream) = failing_hub(Duration::from_millis(300)).await;
    let started = Instant::now();
    let reply = get(SALES, "/slow-body").send(hub.addr).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "first");
    assert!(!reply.complete, "the response must not look finished");
    eventually("the slot is released", || hub.slots.held() == 0).await;
    eventually("the instance's connection is closed", || {
        upstream.open.load(Ordering::SeqCst) == 0
    })
    .await;
}

#[tokio::test]
async fn an_instance_that_dies_before_answering_gives_502() {
    let (hub, _upstream) = failing_hub(Duration::from_secs(5)).await;
    let api = get(SALES, "/die-early").send(hub.addr).await;
    assert_eq!(api.status, 502);
    assert_eq!(api.json()["code"], "instance.lost");
    assert_eq!(api.json()["fault"], "hub");
    let page = get(SALES, "/die-early").browser().send(hub.addr).await;
    assert_eq!(page.status, 502);
    assert!(page.text().contains("Something went wrong"));
    assert_eq!(hub.slots.held(), 0);
}

#[tokio::test]
async fn an_instance_that_cannot_be_reached_gives_502() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("gone.sock");
    let hub = serve(
        StubSlots::always(&missing),
        ProxyConfig::new(DOMAIN),
        true,
        dir,
    )
    .await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let api = get(SALES, "/").send(hub.addr).await;
    assert_eq!(api.status, 502);
    assert_eq!(api.json()["code"], "instance.lost");
    // The socket's path is the Hub's business, not the client's.
    assert!(!api.text().contains("gone.sock"), "{}", api.text());
    assert_eq!(hub.slots.held(), 0);
}

#[tokio::test]
async fn an_instance_that_dies_mid_response_does_not_look_like_a_complete_answer() {
    let (hub, _upstream) = failing_hub(Duration::from_secs(5)).await;
    let reply = get(SALES, "/die-late").send(hub.addr).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("content-length"), Some("100"));
    assert_eq!(reply.text(), "0123456789");
    assert!(!reply.complete);
    eventually("the slot is released", || hub.slots.held() == 0).await;
}

#[tokio::test]
async fn a_client_that_goes_away_mid_response_releases_the_slot() {
    let (hub, upstream) = failing_hub(Duration::from_secs(30)).await;
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    stream
        .write_all(format!("GET /stream HTTP/1.1\r\nHost: {SALES}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut got = Vec::new();
    while !String::from_utf8_lossy(&got).contains("first") {
        let mut chunk = [0u8; 1024];
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        got.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(hub.slots.held(), 1, "held while the response streams");
    assert_eq!(upstream.open.load(Ordering::SeqCst), 1);

    drop(stream);
    eventually("the slot is released", || hub.slots.held() == 0).await;
    eventually("the instance's connection is closed", || {
        upstream.open.load(Ordering::SeqCst) == 0
    })
    .await;
}

#[tokio::test]
async fn a_client_that_goes_away_before_the_answer_releases_the_slot() {
    let (hub, upstream) = failing_hub(Duration::from_secs(30)).await;
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    stream
        .write_all(format!("GET /slow HTTP/1.1\r\nHost: {SALES}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    eventually("the request reaches the instance", || {
        upstream.seen().len() == 1
    })
    .await;
    assert_eq!(hub.slots.held(), 1);
    drop(stream);
    eventually("the slot is released", || hub.slots.held() == 0).await;
    eventually("the instance's connection is closed", || {
        upstream.open.load(Ordering::SeqCst) == 0
    })
    .await;
}

// ---------------------------------------------------------------------------
// Bodies and forwarded headers.

#[tokio::test]
async fn request_bodies_reach_the_instance_with_either_framing() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);

    let big = vec![b'x'; 300_000];
    let reply = call("PUT", SALES, "/upload")
        .body(&big)
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    let seen = upstream.last();
    assert_eq!(seen.body.len(), big.len());
    assert_eq!(seen.header("content-length").as_deref(), Some("300000"));
    assert_eq!(seen.header("transfer-encoding"), None);

    let chunked = format!(
        "POST /upload HTTP/1.1\r\nHost: {SALES}\r\nTransfer-Encoding: chunked\r\n\
         Connection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"
    );
    let reply = parse_reply(&send_raw(hub.addr, chunked.as_bytes()).await);
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "a got hello world");
    assert_eq!(upstream.last().body, b"hello world");
    assert_eq!(hub.slots.held(), 0);
}

#[tokio::test]
async fn several_requests_on_one_connection_each_get_their_own_slot() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    for i in 0..3 {
        let last = if i == 2 { "Connection: close\r\n" } else { "" };
        stream
            .write_all(format!("GET /n{i} HTTP/1.1\r\nHost: {SALES}\r\n{last}\r\n").as_bytes())
            .await
            .unwrap();
        let mut got = Vec::new();
        while !got.ends_with(b"hello from a") {
            let mut chunk = [0u8; 1024];
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&chunk[..n]);
        }
        eventually("the slot is released", || hub.slots.held() == 0).await;
    }
    assert_eq!(hub.slots.granted.load(Ordering::SeqCst), 3);
    assert_eq!(upstream.seen().len(), 3);
}

#[tokio::test]
async fn forwarded_headers_count_only_from_a_trusted_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let mut config = ProxyConfig::new(DOMAIN);
    config.trusted_proxies = vec!["127.0.0.1".parse().unwrap()];
    // The listener itself is plain HTTP; the trusted proxy reports HTTPS.
    let hub = serve(StubSlots::always(&upstream.socket), config, false, dir).await;
    let space = hub.resolver.add("sales");
    let (_, session) = hub.access.signed_in("alice", space);

    let reply = get("internal-name:8080", "/")
        .header("X-Forwarded-For", "203.0.113.9")
        .header("X-Forwarded-Proto", "https")
        .header("X-Forwarded-Host", SALES)
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let seen = upstream.last();
    assert_eq!(
        seen.header("x-forwarded-for").as_deref(),
        Some("203.0.113.9, 127.0.0.1")
    );
    assert_eq!(seen.header("x-forwarded-proto").as_deref(), Some("https"));
    assert_eq!(seen.header("x-forwarded-host").as_deref(), Some(SALES));
    assert_eq!(seen.header("host").as_deref(), Some(SALES));
    assert_eq!(
        hub.slots.last_request().client.as_deref(),
        Some("203.0.113.9")
    );

    // Without the proxy saying HTTPS, the prefixed cookie does not count
    // and none can be set: the browser is told why.
    let reply = get("internal-name:8080", "/")
        .browser()
        .header("X-Forwarded-Host", SALES)
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 400);
}

#[tokio::test]
async fn an_alias_is_a_host_of_its_own_with_a_content_session_of_its_own() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let at_alias = hub.resolver.alias("sales", "shop");
    let alias_host = format!("shop.{DOMAIN}");
    let name_host = format!("sales.{DOMAIN}");
    let (alice, for_name) = hub.access.signed_in("alice", space);
    let for_alias = hub
        .access
        .session_with(alice, "alice", SessionScope::Address(at_alias));

    // Each address serves the space with the session issued for it.
    for (host, session) in [(&name_host, &for_name), (&alias_host, &for_alias)] {
        let page = get(host, "/report")
            .cookie(&format!("__Host-openseat_content={session}"))
            .send(hub.addr)
            .await;
        assert_eq!(page.status, 200, "{host}: {}", page.text());
        assert_eq!(upstream.last().request_line(), "GET /report HTTP/1.1");
        assert_eq!(
            upstream.last().header("x-forwarded-host").as_deref(),
            Some(host.as_str())
        );
    }
    // A content session for one address is not accepted at the other,
    // though the space and the user are the same: there it is no session.
    let forwarded = upstream.seen().len();
    for (host, session) in [(&name_host, &for_alias), (&alias_host, &for_name)] {
        let reply = get(host, "/report")
            .cookie(&format!("__Host-openseat_content={session}"))
            .send(hub.addr)
            .await;
        assert_eq!(reply.status, 401, "{host}");
        assert_eq!(reply.json()["code"], "auth.invalid_credentials");
        let page = get(host, "/report")
            .browser()
            .cookie(&format!("__Host-openseat_content={session}"))
            .send(hub.addr)
            .await;
        assert_eq!(page.status, 302, "{host}");
        assert!(page.set_cookie("__Host-openseat_state").is_some(), "{host}");
    }
    assert_eq!(upstream.seen().len(), forwarded);

    // A browser without a session at the alias starts a flow for the
    // alias, and it can be finished there only.
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));
    let first = get(&alias_host, "/report").browser().send(hub.addr).await;
    assert_eq!(first.status, 302);
    let state = first
        .set_cookie("__Host-openseat_state")
        .and_then(|c| c.split(';').next())
        .and_then(|pair| pair.split_once('='))
        .map(|(_, value)| value.to_owned())
        .unwrap();
    assert_eq!(hub.access.flows.lock().unwrap()[&state].0, at_alias);
    let callback = format!("/.openseat/callback?code={GOOD_CODE}&state={state}");
    let elsewhere = get(&name_host, &callback)
        .browser()
        .cookie(&format!("__Host-openseat_state={state}"))
        .send(hub.addr)
        .await;
    assert_eq!(elsewhere.status, 302);
    assert_eq!(elsewhere.header("location"), Some("/.openseat/refused"));
    assert!(elsewhere.set_cookie("__Host-openseat_content").is_none());
}

const KEY_SHAPED: &str = "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09";

#[tokio::test]
async fn a_token_in_x_openseat_auth_opens_a_private_space_and_leaves_authorization_to_the_app() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let bob = UserId::new();
    hub.access.grants.lock().unwrap().insert((bob, space));
    let token = hub.access.token_for(bob, "bob");
    let bearer = format!("Bearer {token}");
    let shaped = format!("Bearer {KEY_SHAPED}");

    for (alt, own) in [
        (bearer.as_str(), "Bearer app-secret"),
        (token.as_str(), "Basic dXNlcjpwYXNz"),
        (bearer.as_str(), shaped.as_str()),
    ] {
        let reply = get(SALES, "/data")
            .header("X-OpenSeat-Auth", alt)
            .header("Authorization", own)
            .send(hub.addr)
            .await;
        assert_eq!(reply.status, 200, "{own}");
        let seen = upstream.last();
        assert_eq!(seen.header("authorization").as_deref(), Some(own));
        assert_eq!(seen.header("x-openseat-auth"), None);
        // The caller is named as with `Authorization: Bearer`.
        assert_eq!(seen.header("x-openseat-user").as_deref(), Some("bob"));
    }
    // Without it, a 32-letter-and-digit `Authorization` is removed.
    let (_, session) = hub.access.signed_in("carol", space);
    get(SALES, "/data")
        .cookie(&format!("{CONTENT}={session}"))
        .header("Authorization", &shaped)
        .send(hub.addr)
        .await;
    assert_eq!(upstream.last().header("authorization"), None);
    // A Hub credential in `Authorization` never reaches the application,
    // also beside a good `X-OpenSeat-Auth`.
    let other = hub.access.token_for(bob, "bob");
    let reply = get(SALES, "/data")
        .header("X-OpenSeat-Auth", &bearer)
        .header("Authorization", &format!("Bearer {other}"))
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(upstream.last().header("authorization"), None);
    let served = upstream.seen().len();

    // An unknown token, a Connect key, a malformed value and the header
    // sent twice are refused, even beside a good cookie or `Authorization`.
    let refused = |reply: &Reply| {
        assert_eq!(reply.status, 401);
        assert_eq!(reply.json()["code"], "auth.invalid_credentials");
    };
    for alt in ["Bearer ost_unknown", KEY_SHAPED, "Basic abc", "Bearer"] {
        let reply = get(SALES, "/data")
            .header("X-OpenSeat-Auth", alt)
            .header("Authorization", &bearer)
            .cookie(&format!("{CONTENT}={session}"))
            .send(hub.addr)
            .await;
        refused(&reply);
    }
    let reply = get(SALES, "/data")
        .header("X-OpenSeat-Auth", &bearer)
        .header("X-OpenSeat-Auth", &bearer)
        .send(hub.addr)
        .await;
    refused(&reply);
    assert_eq!(upstream.seen().len(), served);
    // A good token of a user without access is forbidden, as in
    // `Authorization`.
    let eve = hub.access.token_for(UserId::new(), "eve");
    let reply = get(SALES, "/data")
        .header("X-OpenSeat-Auth", &eve)
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 403);
}

#[tokio::test]
async fn x_openseat_auth_is_removed_on_a_public_space_and_a_bad_one_is_refused_there_too() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let bob = UserId::new();
    let token = hub.access.token_for(bob, "bob");

    let reply = get(SALES, "/")
        .header("X-OpenSeat-Auth", &token)
        .header("Authorization", "Bearer app-secret")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    let seen = upstream.last();
    assert_eq!(seen.header("x-openseat-auth"), None);
    assert_eq!(
        seen.header("authorization").as_deref(),
        Some("Bearer app-secret")
    );
    let reply = get(SALES, "/")
        .header("X-OpenSeat-Auth", "ost_unknown")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 401);
}

#[tokio::test]
async fn a_public_space_that_passes_authorization_keeps_the_app_s_and_removes_the_hub_s() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    hub.resolver
        .change("sales", |r| r.pass_authorization = true);
    let issued = "bZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09";
    let revoked = "cZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09";
    let unsure = "dZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09";
    {
        let mut keys = hub.access.connect_keys.lock().unwrap();
        keys.insert(issued.to_owned(), Some(true));
        // A revoked key is still one the Hub knows.
        keys.insert(revoked.to_owned(), Some(true));
        keys.insert(unsure.to_owned(), None);
    }
    let unknown = format!("Bearer {KEY_SHAPED}");
    for own in [
        "Bearer app-secret",
        "Basic dXNlcjpwYXNz",
        unknown.as_str(),
        KEY_SHAPED,
    ] {
        let reply = get(SALES, "/")
            .header("Authorization", own)
            .send(hub.addr)
            .await;
        assert_eq!(reply.status, 200, "{own}");
        assert_eq!(
            upstream.last().header("authorization").as_deref(),
            Some(own)
        );
    }
    for hubs in [
        "Bearer ost_unknown".to_owned(),
        "Basic abc, Key osc_x".to_owned(),
        format!("Bearer {issued}"),
        format!("Key {revoked}"),
        format!("Bearer {unsure}"),
    ] {
        let reply = get(SALES, "/")
            .header("Authorization", &hubs)
            .send(hub.addr)
            .await;
        assert_eq!(reply.status, 200, "{hubs}");
        assert_eq!(upstream.last().header("authorization"), None, "{hubs}");
    }
    // Only pieces of a Connect key's shape are looked up.
    let asked = hub.access.connect_asked.lock().unwrap().clone();
    assert_eq!(asked, [KEY_SHAPED, KEY_SHAPED, issued, revoked, unsure]);

    // A Hub token in `Authorization` still names the caller, and is
    // removed.
    let bob = UserId::new();
    let token = hub.access.token_for(bob, "bob");
    get(SALES, "/")
        .header("Authorization", &format!("Bearer {token}"))
        .send(hub.addr)
        .await;
    let seen = upstream.last();
    assert_eq!(seen.header("authorization"), None);
    assert_eq!(seen.header("x-openseat-user").as_deref(), Some("bob"));

    // Off, as before: a Connect key's shape is removed without a look-up.
    hub.resolver
        .change("sales", |r| r.pass_authorization = false);
    hub.access.connect_asked.lock().unwrap().clear();
    get(SALES, "/")
        .header("Authorization", &unknown)
        .send(hub.addr)
        .await;
    assert_eq!(upstream.last().header("authorization"), None);
    get(SALES, "/")
        .header("Authorization", "Bearer app-secret")
        .send(hub.addr)
        .await;
    assert_eq!(
        upstream.last().header("authorization").as_deref(),
        Some("Bearer app-secret")
    );
    assert!(hub.access.connect_asked.lock().unwrap().is_empty());
}
