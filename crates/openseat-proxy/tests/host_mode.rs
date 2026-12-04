//! `content.mode = "host"`: every space on one content host, the address
//! made from its name under `/s/<space>/` and an alias under `/<alias>/`.

mod common;

use common::*;
use openseat_proxy::ProxyConfig;
use openseat_types::id::UserId;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const HOST: &str = "apps.example-apps.com";
const CONTENT: &str = "__Host-openseat_content";
const STATE: &str = "__Host-openseat_state";
const HUB_ORIGIN: &str = "https://hub.example.com";

async fn hub() -> (Hub, Upstream) {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let config = ProxyConfig::host_mode(HOST).with_hub_origin(HUB_ORIGIN);
    let hub = serve(slots, config, true, dir).await;
    hub.access.host_wide.store(true, Ordering::SeqCst);
    (hub, upstream)
}

/// The `state` in the redirect that begins a flow.
fn state_of(begun: &Reply) -> String {
    let location = begun.header("location").expect("a redirect to the Hub");
    assert!(location.starts_with("https://hub.example.com/auth/authorize?"));
    location.split_once("state=").unwrap().1.to_owned()
}

/// The form the Hub's page posts to the root of the content host.
fn posted(code: &str, state: &str) -> Call {
    call("POST", HOST, "/.openseat/callback")
        .browser()
        .header("Origin", HUB_ORIGIN)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("code={code}&state={state}").as_bytes())
}

fn cookie_value(set_cookie: &str) -> &str {
    set_cookie
        .split(';')
        .next()
        .and_then(|pair| pair.split_once('='))
        .map(|(_, value)| value)
        .unwrap()
}

#[tokio::test]
async fn a_space_is_served_under_its_prefix_and_the_bare_prefix_redirects() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);

    let bare = get(HOST, "/s/sales?x=1").send(hub.addr).await;
    assert_eq!(bare.status, 308);
    assert_eq!(bare.header("location"), Some("/s/sales/?x=1"));
    assert!(upstream.seen().is_empty());

    let page = get(HOST, "/s/sales/report/2?tab=1").send(hub.addr).await;
    assert_eq!(page.status, 200, "{}", page.text());
    let seen = upstream.last();
    // The prefix is removed and stated.
    assert_eq!(seen.request_line(), "GET /report/2?tab=1 HTTP/1.1");
    assert_eq!(seen.headers("x-forwarded-prefix"), ["/s/sales"]);
    assert_eq!(seen.header("x-forwarded-host").as_deref(), Some(HOST));
    let front = get(HOST, "/s/sales/").send(hub.addr).await;
    assert_eq!(front.status, 200);
    assert_eq!(upstream.last().request_line(), "GET / HTTP/1.1");
    // The host may carry a port, and its letters any case.
    let cased = get("Apps.Example-Apps.com:8443", "/s/sales/x")
        .send(hub.addr)
        .await;
    assert_eq!(cased.status, 200);
}

#[tokio::test]
async fn an_alias_is_served_directly_under_the_root_and_a_name_only_under_s() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.alias("sales", "shop");
    hub.access.public.lock().unwrap().insert(space);

    let bare = get(HOST, "/shop").send(hub.addr).await;
    assert_eq!(bare.status, 308);
    assert_eq!(bare.header("location"), Some("/shop/"));
    let page = get(HOST, "/shop/cart").send(hub.addr).await;
    assert_eq!(page.status, 200, "{}", page.text());
    let seen = upstream.last();
    assert_eq!(seen.request_line(), "GET /cart HTTP/1.1");
    assert_eq!(seen.headers("x-forwarded-prefix"), ["/shop"]);
    let forwarded = upstream.seen().len();

    // Each address has one path: the name is not at the root, and the
    // alias is not under `/s/`.
    for target in ["/sales/", "/sales", "/s/shop/", "/s/shop"] {
        let reply = get(HOST, target).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{target}");
        assert_eq!(reply.json()["code"], "request.not_found", "{target}");
    }
    assert_eq!(upstream.seen().len(), forwarded);
}

#[tokio::test]
async fn a_path_that_names_no_address_is_not_found_and_another_host_is_not_served() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    for target in [
        "/",
        "/s",
        "/s/",
        "/s/nobody/",
        "/nobody/",
        "/s/Sales/",
        "/s/%73ales/",
        "/.openseat/callback",
        "/s/.openseat/callback",
        "/api/v1/meta",
        "/auth/signin",
        "/favicon.ico",
    ] {
        let reply = get(HOST, target).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{target}");
        assert_eq!(reply.json()["code"], "request.not_found", "{target}");
    }
    // No other host is a space host in this mode: not a name under the
    // content host, and not the Hub's.
    for host in ["sales.apps.example-apps.com", "hub.example.com", "evil.net"] {
        assert!(!hub.proxy.is_space_host(host), "{host}");
        let reply = get(host, "/s/sales/").send(hub.addr).await;
        assert_eq!(reply.status, 421, "{host}");
    }
    assert!(hub.proxy.is_space_host(HOST));
    assert!(hub.proxy.is_space_host("APPS.example-apps.com:443"));
    assert!(upstream.seen().is_empty());
}

#[tokio::test]
async fn a_path_with_an_encoded_separator_or_a_dot_segment_is_refused_with_400() {
    let (hub, upstream) = hub().await;
    let sales = hub.resolver.add("sales");
    hub.resolver.add("private");
    hub.access.public.lock().unwrap().insert(sales);
    for target in [
        "/s/sales/../private/",
        "/s/sales/%2e%2e/private/",
        "/s/sales/.%2E/private/",
        "/s/sales/./x",
        "/s/sales/a%2Fb",
        "/s/sales%2f../private/",
        "/s/sales/a%5cb",
        "/s/../s/private/",
        "/s/sales/..",
    ] {
        let reply = get(HOST, target).send(hub.addr).await;
        assert_eq!(reply.status, 400, "{target}: {}", reply.text());
        assert_eq!(reply.json()["code"], "request.invalid", "{target}");
    }
    // Nothing reached an instance, of this space or of the private one.
    assert!(upstream.seen().is_empty());
    assert!(hub.slots.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_reserved_path_under_a_prefix_is_never_forwarded() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.alias("sales", "shop");
    hub.access.public.lock().unwrap().insert(space);
    for target in [
        "/s/sales/.openseat",
        "/s/sales/.openseat/",
        "/s/sales/.openseat/anything",
        "/shop/.openseat/",
        "/shop/.openseat/anything",
    ] {
        let reply = get(HOST, target).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{target}");
    }
    assert!(upstream.seen().is_empty());
    // Deeper, the name is the application's.
    let reply = get(HOST, "/s/sales/a/.openseat/callback")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn one_content_session_serves_the_host_and_access_is_checked_per_space() {
    let (hub, upstream) = hub().await;
    let sales = hub.resolver.add("sales");
    let reports = hub.resolver.add("reports");
    let secret = hub.resolver.add("secret");
    hub.resolver.alias("reports", "weekly");
    let alice = UserId::new();
    for space in [sales, reports] {
        hub.access.grants.lock().unwrap().insert((alice, space));
    }
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));

    // The flow begins with a redirect to the Hub and no cookie: the
    // callback is a form the Hub's page posts, and a browser sends no
    // `SameSite=Lax` cookie with such a form.
    let first = get(HOST, "/s/sales/report?tab=2")
        .browser()
        .send(hub.addr)
        .await;
    assert_eq!(first.status, 302, "{}", first.text());
    assert!(first.set_cookie(STATE).is_none(), "{:?}", first.headers);
    let state = state_of(&first);
    let callback = posted(GOOD_CODE, &state).send(hub.addr).await;
    assert_eq!(callback.status, 303, "{}", callback.text());
    assert_eq!(callback.header("location"), Some("/s/sales/report?tab=2"));
    assert_eq!(callback.header("cache-control"), Some("no-store"));
    let content = callback.set_cookie(CONTENT).expect("a content session");
    assert!(
        content.ends_with("; HttpOnly; Secure; SameSite=Lax; Path=/"),
        "{content}"
    );
    let session = cookie_value(content).to_owned();
    assert!(upstream.seen().is_empty(), "the callback is not forwarded");

    // The one session opens every address of every space the viewer may
    // open, without a second flow.
    for target in ["/s/sales/", "/s/reports/", "/weekly/"] {
        let page = get(HOST, target)
            .browser()
            .cookie(&format!("{CONTENT}={session}"))
            .send(hub.addr)
            .await;
        assert_eq!(page.status, 200, "{target}: {}", page.text());
        assert_eq!(
            upstream.last().header("x-openseat-user").as_deref(),
            Some("alice")
        );
        // The Hub's cookie is not passed to the application.
        assert_eq!(upstream.last().header("cookie"), None);
    }
    // And never a space they may not open.
    let forwarded = upstream.seen().len();
    let denied = get(HOST, "/s/secret/")
        .browser()
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(denied.status, 403, "{}", denied.text());
    assert_eq!(upstream.seen().len(), forwarded);
    let _ = secret;
}

#[tokio::test]
async fn an_address_has_no_callback_of_its_own_and_a_code_shown_there_gives_no_session() {
    let (hub, upstream) = hub().await;
    let sales = hub.resolver.add("sales");
    hub.resolver.alias("sales", "shop");
    let alice = UserId::new();
    hub.access.grants.lock().unwrap().insert((alice, sales));
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));
    // The path of an address is within reach of its space's pages and of
    // a worker they register, so the flow never ends there.
    for under in ["/s/sales", "/shop"] {
        let first = get(HOST, &format!("{under}/"))
            .browser()
            .send(hub.addr)
            .await;
        let state = state_of(&first);
        for method in ["GET", "POST"] {
            let reply = call(
                method,
                HOST,
                &format!("{under}/.openseat/callback?code={GOOD_CODE}&state={state}"),
            )
            .browser()
            .header("Origin", HUB_ORIGIN)
            .cookie(&format!("{STATE}={state}"))
            .body(format!("code={GOOD_CODE}&state={state}").as_bytes())
            .send(hub.addr)
            .await;
            assert_eq!(reply.status, 404, "{method} {under}");
            assert!(reply.set_cookie(CONTENT).is_none());
        }
    }
    assert!(upstream.seen().is_empty());
}

#[tokio::test]
async fn the_form_is_taken_from_the_hub_s_origin_only_and_a_code_that_came_is_used_up() {
    let (hub, upstream) = hub().await;
    let sales = hub.resolver.add("sales");
    let alice = UserId::new();
    hub.access.grants.lock().unwrap().insert((alice, sales));
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));
    let first = get(HOST, "/s/sales/").browser().send(hub.addr).await;
    let state = state_of(&first);
    let form = format!("code={GOOD_CODE}&state={state}");

    // A page of a space on the content host, a page of another site, a
    // client that states no origin or two, and the Hub's host with another
    // scheme or port: none of them is the Hub's page.
    let content_origin = format!("https://{HOST}");
    let wrong: [&[&str]; 7] = [
        &[&content_origin],
        &["https://evil.example.com"],
        &["null"],
        &[],
        &[HUB_ORIGIN, &content_origin],
        &["http://hub.example.com"],
        &["https://hub.example.com:8443"],
    ];
    for origins in wrong {
        let mut request = call("POST", HOST, "/.openseat/callback")
            .browser()
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form.as_bytes());
        for origin in origins {
            request = request.header("Origin", origin);
        }
        let reply = request.send(hub.addr).await;
        // Never a page here, never a session, never the code.
        assert_eq!(reply.status, 303, "{origins:?}");
        assert_eq!(
            reply.header("location"),
            Some("/.openseat/refused"),
            "{origins:?}"
        );
        assert!(reply.set_cookie(CONTENT).is_none(), "{origins:?}");
        assert!(reply.text().is_empty(), "{origins:?}");
    }
    // Each time the code was presented to the decider with a state that
    // fits no code, which uses it up; the flow itself was never completed.
    assert_eq!(
        *hub.access.presented.lock().unwrap(),
        vec![(GOOD_CODE.to_owned(), String::new()); 7]
    );
    assert_eq!(hub.access.flows.lock().unwrap().len(), 1);

    // What the Hub's own page posts but is not right is refused the same
    // way: a wrong code, a state of no flow, no code, a body too large.
    let big = format!("code={GOOD_CODE}&state={}", "x".repeat(9000));
    for body in [
        format!("code=wrong&state={state}"),
        format!("code={GOOD_CODE}&state=made-up"),
        format!("state={state}"),
        format!("code={GOOD_CODE}&code={GOOD_CODE}&state={state}"),
        big,
    ] {
        let reply = call("POST", HOST, "/.openseat/callback")
            .browser()
            .header("Origin", HUB_ORIGIN)
            .body(body.as_bytes())
            .send(hub.addr)
            .await;
        assert_eq!(reply.status, 303, "{}", &body[..20]);
        assert_eq!(reply.header("location"), Some("/.openseat/refused"));
        assert!(reply.set_cookie(CONTENT).is_none());
    }

    // Where the browser ends: a page that says so, at an address that
    // carries nothing.
    let told = get(HOST, "/.openseat/refused")
        .browser()
        .send(hub.addr)
        .await;
    assert_eq!(told.status, 403);
    assert!(told.text().contains("did not complete"), "{}", told.text());
    // The root's reserved path is the Hub's whatever is asked of it.
    for (method, target) in [
        ("GET", "/.openseat"),
        ("GET", "/.openseat/"),
        ("GET", "/.openseat/callback"),
        ("GET", "/.openseat/callback?code=x&state=y"),
        ("PUT", "/.openseat/callback"),
        ("POST", "/.openseat/callback/x"),
        ("POST", "/.openseat/refused"),
        ("GET", "/.openseat/sw.js"),
    ] {
        let reply = call(method, HOST, target).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{method} {target}");
    }
    assert!(upstream.seen().is_empty(), "nothing of it is forwarded");
}

#[tokio::test]
async fn without_the_hub_s_origin_configured_no_form_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let hub = serve(slots, ProxyConfig::host_mode(HOST), true, dir).await;
    hub.access.host_wide.store(true, Ordering::SeqCst);
    let sales = hub.resolver.add("sales");
    let alice = UserId::new();
    hub.access.grants.lock().unwrap().insert((alice, sales));
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));
    let first = get(HOST, "/s/sales/").browser().send(hub.addr).await;
    let state = state_of(&first);
    let reply = posted(GOOD_CODE, &state).send(hub.addr).await;
    assert_eq!(reply.status, 303);
    assert_eq!(reply.header("location"), Some("/.openseat/refused"));
    assert!(reply.set_cookie(CONTENT).is_none());
}

#[tokio::test]
async fn a_return_path_outside_the_address_is_replaced_by_its_front_page() {
    let (hub, _upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let at_alias = hub.resolver.alias("sales", "shop");
    let alice = UserId::new();
    hub.access.grants.lock().unwrap().insert((alice, space));
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));
    *hub.access.fronts.lock().unwrap() = vec![
        (generated(space), "/s/sales/".to_owned()),
        (at_alias, "/shop/".to_owned()),
    ];
    for (n, (at, path, lands)) in [
        (generated(space), "/s/other/", "/s/sales/"),
        (generated(space), "/shop/x", "/s/sales/"),
        (generated(space), "/", "/s/sales/"),
        (generated(space), "/.openseat/callback", "/s/sales/"),
        (generated(space), "/s/sales/../other/", "/s/sales/"),
        (generated(space), "/s/sales/x?y=1", "/s/sales/x?y=1"),
        (at_alias, "/s/sales/x", "/shop/"),
        (at_alias, "/shopping/", "/shop/"),
        (at_alias, "/shop/x", "/shop/x"),
    ]
    .into_iter()
    .enumerate()
    {
        let state = format!("planted-{n}");
        hub.access
            .flows
            .lock()
            .unwrap()
            .insert(state.clone(), (at, path.to_owned()));
        let callback = posted(GOOD_CODE, &state).send(hub.addr).await;
        assert_eq!(callback.status, 303, "{path}: {}", callback.text());
        assert_eq!(callback.header("location"), Some(lands), "{path}");
    }
}

#[tokio::test]
async fn an_application_s_cookies_stay_beneath_its_prefix_and_it_gets_no_service_worker_scope() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let socket = upstream.socket.clone();
    let slots = StubSlots::new(move |_| Plan::Grant {
        socket: socket.clone(),
        routing: Some("to-a".to_owned()),
    });
    let hub = serve(slots, ProxyConfig::host_mode(HOST), true, dir).await;
    let space = hub.resolver.add("sales");
    hub.resolver.alias("sales", "shop");
    hub.access.public.lock().unwrap().insert(space);

    for (target, prefix) in [("/s/sales/cookies", "/s/sales"), ("/shop/cookies", "/shop")] {
        let reply = get(HOST, target).send(hub.addr).await;
        assert_eq!(reply.status, 200);
        let mut cookies = reply.headers("set-cookie");
        cookies.sort_unstable();
        // The application's cookie has its path forced beneath the prefix
        // and no `Domain`; the Hub's names are not the application's to
        // set; the routing cookie is the space's own, under the address.
        assert_eq!(
            cookies,
            [
                format!(
                    "__Secure-openseat_route_{space}=to-a; HttpOnly; Secure; SameSite=Lax; Path={prefix}/"
                ),
                format!("app=1; Path={prefix}/; HttpOnly"),
                "plain=2".to_owned(),
            ],
            "{target}"
        );
        assert_eq!(reply.header("service-worker-allowed"), None, "{target}");
        assert_eq!(reply.header("x-app"), Some("kept"));
    }
    assert_eq!(hub.slots.held(), 0);
}

#[tokio::test]
async fn the_routing_cookie_of_a_space_is_read_under_its_own_name_only() {
    let (hub, _upstream) = hub().await;
    let sales = hub.resolver.add("sales");
    let other = hub.resolver.add("other");
    for space in [sales, other] {
        hub.access.public.lock().unwrap().insert(space);
    }
    let cookie = format!(
        "__Secure-openseat_route_{sales}=for-sales; __Secure-openseat_route_{other}=for-other; \
         __Secure-openseat_route=nameless; theme=dark"
    );
    get(HOST, "/s/sales/").cookie(&cookie).send(hub.addr).await;
    assert_eq!(
        hub.slots.last_request().routing.as_deref(),
        Some("for-sales")
    );
    get(HOST, "/s/other/").cookie(&cookie).send(hub.addr).await;
    assert_eq!(
        hub.slots.last_request().routing.as_deref(),
        Some("for-other")
    );
}

#[tokio::test]
async fn a_redirect_to_a_path_on_the_same_host_is_given_the_prefix_that_was_removed() {
    let (hub, _upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.alias("sales", "shop");
    hub.access.public.lock().unwrap().insert(space);
    for (asked, answered) in [
        // A path the application wrote without knowing its prefix.
        ("/s/sales/go?/login", "/s/sales/login"),
        ("/s/sales/go?/", "/s/sales/"),
        ("/s/sales/go?/a/b?x=1", "/s/sales/a/b?x=1"),
        ("/shop/go?/login", "/shop/login"),
        // A path that only begins like the prefix is not under it.
        ("/s/sales/go?/s/salesman", "/s/sales/s/salesman"),
        // One that is under the prefix already is the application's own
        // doing: a type that knows its prefix writes it.
        ("/s/sales/go?/s/sales/login", "/s/sales/login"),
        ("/s/sales/go?/s/sales", "/s/sales"),
        ("/s/sales/go?/s/sales?x=1", "/s/sales?x=1"),
        // A full address, another host, and a location relative to the
        // page are not paths on this host; they are left alone.
        ("/s/sales/go?https://example.org/x", "https://example.org/x"),
        ("/s/sales/go?//example.org/x", "//example.org/x"),
        ("/s/sales/go?login", "login"),
        ("/s/sales/go?../x", "../x"),
        ("/s/sales/go??x=1", "?x=1"),
    ] {
        let reply = get(HOST, asked).send(hub.addr).await;
        assert_eq!(reply.status, 302, "{asked}");
        assert_eq!(reply.header("location"), Some(answered), "{asked}");
    }
}

#[tokio::test]
async fn through_an_alias_a_redirect_under_the_space_s_own_address_stays_under_the_alias() {
    let (hub, _upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.alias("sales", "shop");
    hub.access.public.lock().unwrap().insert(space);
    for (asked, answered) in [
        ("/shop/go?/s/sales/login", "/shop/login"),
        ("/shop/go?/s/sales", "/shop"),
        ("/shop/go?/s/sales?x=1", "/shop?x=1"),
        ("/shop/go?/shop/login", "/shop/login"),
        // Another space's address is a path like any other.
        ("/shop/go?/s/salesman/x", "/shop/s/salesman/x"),
        ("/shop/go?/s/other/x", "/shop/s/other/x"),
    ] {
        let reply = get(HOST, asked).send(hub.addr).await;
        assert_eq!(reply.header("location"), Some(answered), "{asked}");
    }
}

#[tokio::test]
async fn every_header_that_names_a_path_on_the_host_gets_the_prefix() {
    let (hub, _upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.alias("sales", "shop");
    hub.access.public.lock().unwrap().insert(space);

    let reply = get(HOST, "/s/sales/beyond").send(hub.addr).await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.header("content-location"),
        Some("/s/sales/report.json")
    );
    assert_eq!(reply.header("refresh"), Some("5; url=/s/sales/next"));
    assert_eq!(
        reply.headers("link"),
        [
            "</s/sales/style.css>; rel=preload; as=style, <https://cdn.example/x.js>; rel=preload",
            "</s/sales/app.js>; rel=preload; title=\"a <b>\"",
        ]
    );

    let reply = get(HOST, "/shop/beyond").send(hub.addr).await;
    assert_eq!(reply.header("content-location"), Some("/shop/report.json"));
    assert_eq!(reply.header("refresh"), Some("5; url=/shop/next"));
    assert_eq!(
        reply.headers("link"),
        [
            "</shop/style.css>; rel=preload; as=style, <https://cdn.example/x.js>; rel=preload",
            "</shop/app.js>; rel=preload; title=\"a <b>\"",
        ]
    );
}

#[tokio::test]
async fn an_application_cannot_clear_the_host_s_data_or_set_a_cookie_for_the_whole_host() {
    let (hub, _upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);

    let reply = get(HOST, "/s/sales/beyond").send(hub.addr).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("clear-site-data"), None);
    // A `__Host-` cookie is for the whole host and cannot be limited to a
    // path, so it is left out; the others are limited.
    assert_eq!(reply.headers("set-cookie"), ["kept=1; Path=/s/sales/"]);
}

#[tokio::test]
async fn a_path_whose_first_segment_inside_the_space_is_empty_is_refused() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.alias("sales", "shop");
    hub.access.public.lock().unwrap().insert(space);
    for path in [
        "/s/sales//evil.example/x",
        "/s/sales//",
        "/shop//evil.example/x",
    ] {
        let reply = get(HOST, path).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{path}");
    }
    assert!(upstream.seen().is_empty(), "nothing was forwarded");
    // Empty segments further in are the application's business.
    let reply = get(HOST, "/s/sales/a//b").send(hub.addr).await;
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn a_type_that_keeps_the_prefix_is_asked_for_the_whole_path_and_its_redirects_are_its_own() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver
        .change("sales", |route| route.strip_prefix = false);
    hub.access.public.lock().unwrap().insert(space);

    let page = get(HOST, "/s/sales/report?tab=2").send(hub.addr).await;
    assert_eq!(page.status, 200);
    let seen = upstream.last();
    assert_eq!(seen.request_line(), "GET /s/sales/report?tab=2 HTTP/1.1");
    assert_eq!(seen.headers("x-forwarded-prefix"), ["/s/sales"]);
    // The bare prefix still redirects, and the reserved path is the Hub's.
    assert_eq!(get(HOST, "/s/sales").send(hub.addr).await.status, 308);
    let reserved = get(HOST, "/s/sales/.openseat/x").send(hub.addr).await;
    assert_eq!(reserved.status, 404);
}

#[tokio::test]
async fn a_type_that_names_a_base_path_header_gets_the_prefix_in_it_and_never_the_client_s_value() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.change("sales", |route| {
        route.base_path_header = Some("X-Script-Name".to_owned());
    });
    hub.access.public.lock().unwrap().insert(space);

    // The prefix is removed from the path and stated in the header. What
    // the browser sent under the name is gone.
    let page = get(HOST, "/s/sales/report?tab=2")
        .header("X-Script-Name", "/admin")
        .header("x-script-name", "/other")
        .send(hub.addr)
        .await;
    assert_eq!(page.status, 200);
    let seen = upstream.last();
    assert_eq!(seen.request_line(), "GET /report?tab=2 HTTP/1.1");
    assert_eq!(seen.headers("x-script-name"), ["/s/sales"]);
    assert_eq!(seen.headers("x-forwarded-prefix"), ["/s/sales"]);

    // A space whose type names no header: the browser's header passes as
    // any other header does, and the proxy adds none.
    let other = hub.resolver.add("plain");
    hub.access.public.lock().unwrap().insert(other);
    let page = get(HOST, "/s/plain/").send(hub.addr).await;
    assert_eq!(page.status, 200);
    assert!(upstream.last().headers("x-script-name").is_empty());

    // A name the plan could not have named is not written, should a
    // stored plan ever hold one.
    hub.resolver.change("sales", |route| {
        route.base_path_header = Some("X-Forwarded-User".to_owned());
    });
    let page = get(HOST, "/s/sales/").send(hub.addr).await;
    assert_eq!(page.status, 200);
    let written = upstream.last();
    assert!(
        written
            .headers("x-forwarded-user")
            .iter()
            .all(|value| value != "/s/sales")
    );
}

#[tokio::test]
async fn a_request_from_a_page_of_another_site_is_refused_and_the_content_host_s_own_is_not() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    for origin in [
        "https://evil.net",
        "https://hub.example.com",
        "https://sales.apps.example-apps.com",
        "null",
    ] {
        let reply = call("POST", HOST, "/s/sales/items")
            .header("Origin", origin)
            .body(b"x")
            .send(hub.addr)
            .await;
        assert_eq!(reply.status, 403, "{origin}");
        assert_eq!(reply.json()["code"], "auth.origin_refused");
    }
    assert!(upstream.seen().is_empty());
    // Every space has the content host's origin: this the mode gives up.
    let reply = call("POST", HOST, "/s/sales/items")
        .header("Origin", "https://apps.example-apps.com")
        .body(b"x")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(upstream.last().request_line(), "POST /items HTTP/1.1");
}

#[tokio::test]
async fn a_websocket_under_a_prefix_reaches_the_instance_at_the_path_inside_the_space() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    let request = format!(
        "GET /s/sales/websocket/ HTTP/1.1\r\nHost: {HOST}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\nOrigin: https://{HOST}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(stream.read(&mut byte).await.unwrap(), 1, "closed early");
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    stream
        .write_all(&frame(0x1, b"ping me", true))
        .await
        .unwrap();
    let (opcode, payload) = read_frame(&mut stream).await.unwrap();
    assert_eq!((opcode, payload.as_slice()), (0x1, b"ping me".as_slice()));
    let seen = upstream.last();
    assert_eq!(seen.request_line(), "GET /websocket/ HTTP/1.1");
    assert_eq!(seen.headers("x-forwarded-prefix"), ["/s/sales"]);
}

/// Opens a WebSocket at `path` and checks that it echoes.
async fn open_socket(hub: &Hub, path: &str) -> TcpStream {
    open_socket_with(hub, path, "").await
}

/// Opens a WebSocket at `path`, with `headers` (each ending in CRLF), and
/// checks that it echoes.
async fn open_socket_with(hub: &Hub, path: &str, headers: &str) -> TcpStream {
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\nOrigin: https://{HOST}\r\n{headers}\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(stream.read(&mut byte).await.unwrap(), 1, "closed early");
        head.push(byte[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 101"));
    stream.write_all(&frame(0x1, b"hello", true)).await.unwrap();
    let (opcode, payload) = read_frame(&mut stream).await.unwrap();
    assert_eq!((opcode, payload.as_slice()), (0x1, b"hello".as_slice()));
    stream
}

#[tokio::test]
async fn a_websocket_ends_when_the_session_it_was_opened_with_ends() {
    let (hub, _upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let alice = UserId::new();
    hub.access.grants.lock().unwrap().insert((alice, space));
    let ending = hub.access.host_session(alice, "alice");
    let lasting = hub.access.host_session(alice, "alice");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let now = i64::try_from(now).unwrap();
    hub.access.set_end(&ending, now + 1_500);
    hub.access.set_end(&lasting, now + 3_600_000);
    let cookie = |value: &str| format!("Cookie: {CONTENT}={value}\r\n");
    let mut short = open_socket_with(&hub, "/s/sales/websocket/", &cookie(&ending)).await;
    let mut long = open_socket_with(&hub, "/s/sales/websocket/", &cookie(&lasting)).await;
    assert_eq!(hub.slots.held(), 2);
    // The first is closed when its session ends, and its slot given back.
    let mut rest = Vec::new();
    let ended = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        short.read_to_end(&mut rest),
    )
    .await;
    assert!(ended.is_ok(), "the WebSocket outlived its session");
    eventually("the slot to be given back", || hub.slots.held() == 1).await;
    // The other is open as long as its own session.
    long.write_all(&frame(0x1, b"still", true)).await.unwrap();
    assert_eq!(read_frame(&mut long).await.unwrap().1, b"still");
}

#[tokio::test]
async fn a_websocket_opened_through_an_alias_ends_when_the_alias_is_removed() {
    let (hub, _upstream) = hub().await;
    let open = std::sync::Arc::new(openseat_proxy::OpenAddresses::default());
    hub.proxy.close_with(open.clone());
    let space = hub.resolver.add("sales");
    let at_alias = hub.resolver.alias("sales", "shop");
    hub.access.public.lock().unwrap().insert(space);

    let mut by_name = open_socket(&hub, "/s/sales/websocket/").await;
    let mut by_alias = open_socket(&hub, "/shop/websocket/").await;
    let mut second = open_socket(&hub, "/shop/websocket/").await;
    assert_eq!(hub.slots.held(), 3);

    // Removing some other address closes nothing.
    open.close(openseat_types::id::AddressId::new());
    by_alias
        .write_all(&frame(0x1, b"still", true))
        .await
        .unwrap();
    assert_eq!(read_frame(&mut by_alias).await.unwrap().1, b"still");

    // The alias is removed: what is open through it ends, and its slots
    // are given back.
    open.close(at_alias.address_id);
    for socket in [&mut by_alias, &mut second] {
        let mut rest = Vec::new();
        let ended = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            socket.read_to_end(&mut rest),
        )
        .await;
        assert!(ended.is_ok(), "the WebSocket stayed open");
    }
    eventually("the slots to be given back", || hub.slots.held() == 1).await;
    // The one through the name is not touched.
    by_name.write_all(&frame(0x1, b"here", true)).await.unwrap();
    assert_eq!(read_frame(&mut by_name).await.unwrap().1, b"here");

    // A request that found the alias before it was removed and whose
    // WebSocket opens only now (the resolver of this test still knows
    // the removed address) gets its `101` and is closed at once: nothing
    // stays open through an address that is gone.
    let mut late = TcpStream::connect(hub.addr).await.unwrap();
    let request = format!(
        "GET /shop/websocket/ HTTP/1.1\r\nHost: {HOST}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\nOrigin: https://{HOST}\r\n\r\n"
    );
    late.write_all(request.as_bytes()).await.unwrap();
    let mut all = Vec::new();
    let ended = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        late.read_to_end(&mut all),
    )
    .await;
    assert!(ended.is_ok(), "the late WebSocket stayed open");
    assert!(
        all.starts_with(b"HTTP/1.1 101"),
        "{}",
        String::from_utf8_lossy(&all)
    );
    eventually("the late slot to be given back", || hub.slots.held() == 1).await;

    // The alias is added again, to this space or another. It is a new
    // address: it starts with nothing open, removing the old one again
    // does not touch it, and its own removal closes what was opened
    // since.
    let added = hub.resolver.alias("sales", "shop");
    assert_ne!(added.address_id, at_alias.address_id);
    let mut again = open_socket(&hub, "/shop/websocket/").await;
    open.close(at_alias.address_id);
    again.write_all(&frame(0x1, b"mine", true)).await.unwrap();
    assert_eq!(read_frame(&mut again).await.unwrap().1, b"mine");
    open.close(added.address_id);
    let mut rest = Vec::new();
    let ended = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        again.read_to_end(&mut rest),
    )
    .await;
    assert!(ended.is_ok(), "the WebSocket stayed open");
}

#[tokio::test]
async fn websockets_on_the_content_host_end_when_their_addresses_stop_serving_and_may_open_again() {
    let (hub, _upstream) = hub().await;
    let open = std::sync::Arc::new(openseat_proxy::OpenAddresses::default());
    hub.proxy.close_with(open.clone());
    let space = hub.resolver.add("sales");
    let at_alias = hub.resolver.alias("sales", "shop");
    hub.access.public.lock().unwrap().insert(space);
    let at_name = generated(space).address_id;

    let mut by_name = open_socket(&hub, "/s/sales/websocket/").await;
    let mut by_alias = open_socket(&hub, "/shop/websocket/").await;
    // The space's first custom domain is attached: the hub closes its
    // addresses on the content host, the one made from its name too.
    open.close(at_name);
    open.close(at_alias.address_id);
    for socket in [&mut by_name, &mut by_alias] {
        let mut rest = Vec::new();
        let ended = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            socket.read_to_end(&mut rest),
        )
        .await;
        assert!(ended.is_ok(), "the WebSocket stayed open");
    }
    eventually("the slots to be given back", || hub.slots.held() == 0).await;

    // The domain is removed again: the addresses serve, and what is
    // opened through them stays open.
    open.reopen(at_name);
    open.reopen(at_alias.address_id);
    let mut again = open_socket(&hub, "/s/sales/websocket/").await;
    again.write_all(&frame(0x1, b"back", true)).await.unwrap();
    assert_eq!(read_frame(&mut again).await.unwrap().1, b"back");
}
