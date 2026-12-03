//! Custom domains: a space served at a host name of its own, at the root,
//! in `subdomain` and in `host` mode.

mod common;

use common::*;
use openseat_proxy::ProxyConfig;
use openseat_types::id::UserId;
use openseat_types::ports::SessionScope;
use std::sync::atomic::Ordering;

const DOMAIN_NAME: &str = "sales.example.org";
const CONTENT_HOST: &str = "apps.example-apps.com";
const CONTENT: &str = "__Host-openseat_content";
const STATE: &str = "__Host-openseat_state";

async fn subdomain_hub(custom_domains: bool) -> (Hub, Upstream) {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let config = ProxyConfig {
        custom_domains,
        ..ProxyConfig::new(DOMAIN)
    };
    (serve(slots, config, true, dir).await, upstream)
}

async fn host_hub() -> (Hub, Upstream) {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let config = ProxyConfig {
        custom_domains: true,
        ..ProxyConfig::host_mode(CONTENT_HOST).with_hub_origin("https://hub.example.com")
    };
    let hub = serve(slots, config, true, dir).await;
    hub.access.host_wide.store(true, Ordering::SeqCst);
    (hub, upstream)
}

fn cookie_pair(set_cookie: &str) -> &str {
    set_cookie.split(';').next().unwrap()
}

#[tokio::test]
async fn a_domain_is_served_at_its_root_and_an_unknown_one_is_no_host_of_this_server() {
    let (hub, upstream) = subdomain_hub(true).await;
    let space = hub.resolver.add("sales");
    hub.resolver.domain("sales", DOMAIN_NAME);
    hub.access.public.lock().unwrap().insert(space);

    let page = get("Sales.Example.org:8443", "/report?x=1")
        .send(hub.addr)
        .await;
    assert_eq!(page.status, 200, "{}", page.text());
    let seen = upstream.last();
    assert_eq!(seen.request_line(), "GET /report?x=1 HTTP/1.1");
    assert!(seen.headers("x-forwarded-prefix").is_empty());

    for host in ["other.example.org", "removed.example.org", "localhost"] {
        let reply = get(host, "/").send(hub.addr).await;
        assert_eq!(reply.status, 421, "{host}");
    }

    // With custom domains off, no host outside the content domain is one.
    let (off, _upstream) = subdomain_hub(false).await;
    let space = off.resolver.add("sales");
    off.resolver.domain("sales", DOMAIN_NAME);
    off.access.public.lock().unwrap().insert(space);
    assert_eq!(get(DOMAIN_NAME, "/").send(off.addr).await.status, 421);
}

#[tokio::test]
async fn the_flow_at_a_domain_returns_to_it_and_its_session_is_good_there_only() {
    let (hub, upstream) = subdomain_hub(true).await;
    let space = hub.resolver.add("sales");
    let at = hub.resolver.domain("sales", DOMAIN_NAME);
    let user = UserId::new();
    hub.access.grants.lock().unwrap().insert((user, space));
    *hub.access.flow_user.lock().unwrap() = Some((user, "alice".into()));

    let begun = get(DOMAIN_NAME, "/report").browser().send(hub.addr).await;
    assert_eq!(begun.status, 302);
    let state_cookie = begun.set_cookie(STATE).expect("a state cookie");
    assert!(state_cookie.contains("Path=/;"), "{state_cookie}");
    let state = cookie_pair(state_cookie)
        .split_once('=')
        .unwrap()
        .1
        .to_owned();
    // The flow names the domain's address.
    assert_eq!(hub.access.flows.lock().unwrap()[&state].0, at);

    let back = get(
        DOMAIN_NAME,
        &format!("/.openseat/callback?code={GOOD_CODE}&state={state}"),
    )
    .browser()
    .cookie(cookie_pair(state_cookie))
    .send(hub.addr)
    .await;
    assert_eq!(back.status, 302, "{}", back.text());
    assert_eq!(back.header("location"), Some("/report"));
    let session = back.set_cookie(CONTENT).expect("a content session");
    assert!(
        session.contains("HttpOnly; Secure; SameSite=Lax; Path=/"),
        "{session}"
    );

    let page = get(DOMAIN_NAME, "/report")
        .browser()
        .cookie(cookie_pair(session))
        .send(hub.addr)
        .await;
    assert_eq!(page.status, 200, "{}", page.text());
    // A browser keeps the cookie at the domain; sent to the space's other
    // address anyway, it counts as no session there: the browser is sent
    // to sign in for that address, and nothing reaches the space.
    let forwarded = upstream.seen().len();
    let elsewhere = get(&format!("sales.{DOMAIN}"), "/report")
        .browser()
        .cookie(cookie_pair(session))
        .send(hub.addr)
        .await;
    assert_eq!(elsewhere.status, 302, "{}", elsewhere.text());
    let state = elsewhere.set_cookie(STATE).expect("a state cookie");
    let state = cookie_pair(state).split_once('=').unwrap().1.to_owned();
    assert_ne!(hub.access.flows.lock().unwrap()[&state].0, at);
    // An API client is told to sign in.
    let api = get(&format!("sales.{DOMAIN}"), "/report")
        .cookie(cookie_pair(session))
        .send(hub.addr)
        .await;
    assert_eq!(api.status, 401, "{}", api.text());
    assert_eq!(api.json()["code"], "auth.invalid_credentials");
    assert_eq!(upstream.seen().len(), forwarded);
}

#[tokio::test]
async fn a_page_of_another_servable_address_of_the_space_is_its_own_origin() {
    let (hub, _upstream) = subdomain_hub(true).await;
    let space = hub.resolver.add("sales");
    hub.resolver.domain("sales", DOMAIN_NAME);
    hub.access.public.lock().unwrap().insert(space);
    let host = format!("sales.{DOMAIN}");
    let post = |origin: &'static str| {
        call("POST", &host, "/form")
            .header("Origin", origin)
            .body(b"x=1")
    };
    let refused = post("https://sales.example.org").send(hub.addr).await;
    assert_eq!(refused.status, 403);
    assert_eq!(refused.json()["code"], "auth.origin_refused");
    hub.resolver.change("sales", |route| {
        route.own_origins = vec!["https://sales.example.org".into()];
    });
    let taken = post("https://sales.example.org").send(hub.addr).await;
    assert_eq!(taken.status, 200, "{}", taken.text());
    let other = post("https://other.example.org").send(hub.addr).await;
    assert_eq!(other.status, 403);
}

#[tokio::test]
async fn in_host_mode_a_space_with_a_domain_answers_404_on_the_content_host() {
    let (hub, upstream) = host_hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.alias("sales", "shop");
    let other = hub.resolver.add("other");
    hub.access.public.lock().unwrap().insert(space);
    hub.access.public.lock().unwrap().insert(other);
    assert_eq!(
        get(CONTENT_HOST, "/s/sales/").send(hub.addr).await.status,
        200
    );

    hub.resolver.domain("sales", DOMAIN_NAME);
    let forwarded = upstream.seen().len();
    for target in ["/s/sales/", "/s/sales/x", "/shop/", "/shop/x"] {
        let reply = get(CONTENT_HOST, target).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{target}");
        assert_eq!(reply.json()["code"], "request.not_found");
    }
    assert_eq!(upstream.seen().len(), forwarded);
    // Other spaces are served as before; the space at its domain, at the
    // root.
    assert_eq!(
        get(CONTENT_HOST, "/s/other/").send(hub.addr).await.status,
        200
    );
    let page = get(DOMAIN_NAME, "/x").send(hub.addr).await;
    assert_eq!(page.status, 200, "{}", page.text());
    assert_eq!(upstream.last().request_line(), "GET /x HTTP/1.1");
}

#[tokio::test]
async fn in_host_mode_the_flow_at_a_domain_ends_at_the_domain_and_the_host_s_session_is_not_good_there()
 {
    let (hub, _upstream) = host_hub().await;
    let space = hub.resolver.add("sales");
    let at = hub.resolver.domain("sales", DOMAIN_NAME);
    hub.access.domains.lock().unwrap().push(at);
    let user = UserId::new();
    hub.access.grants.lock().unwrap().insert((user, space));
    *hub.access.flow_user.lock().unwrap() = Some((user, "alice".into()));

    // The session of the content host is not taken at the domain.
    let host_wide = hub.access.session_with(user, "alice", SessionScope::Host);
    let begun = get(DOMAIN_NAME, "/")
        .browser()
        .cookie(&format!("{CONTENT}={host_wide}"))
        .send(hub.addr)
        .await;
    assert_eq!(begun.status, 302);
    // The domain keeps a state cookie, as a host of its own does.
    let state_cookie = begun.set_cookie(STATE).expect("a state cookie");
    let state = cookie_pair(state_cookie)
        .split_once('=')
        .unwrap()
        .1
        .to_owned();
    let back = get(
        DOMAIN_NAME,
        &format!("/.openseat/callback?code={GOOD_CODE}&state={state}"),
    )
    .browser()
    .cookie(cookie_pair(state_cookie))
    .send(hub.addr)
    .await;
    assert_eq!(back.status, 302, "{}", back.text());
    assert_eq!(back.header("location"), Some("/"));
    let session = back.set_cookie(CONTENT).expect("a content session");
    assert!(session.contains("Path=/"), "{session}");
    let page = get(DOMAIN_NAME, "/")
        .browser()
        .cookie(cookie_pair(session))
        .send(hub.addr)
        .await;
    assert_eq!(page.status, 200, "{}", page.text());
}

#[tokio::test]
async fn in_host_mode_the_content_host_is_never_an_own_origin_of_a_space_with_a_domain() {
    let (hub, upstream) = host_hub().await;
    let space = hub.resolver.add("sales");
    hub.resolver.domain("sales", DOMAIN_NAME);
    hub.access.public.lock().unwrap().insert(space);
    // Whatever the resolver says, a page on the content host is a page of
    // whichever space is served there, and not of this one.
    hub.resolver.change(DOMAIN_NAME, |route| {
        route.own_origins = vec![
            format!("https://{CONTENT_HOST}"),
            format!("https://{DOMAIN_NAME}"),
        ];
    });
    let post = |origin: String| {
        call("POST", DOMAIN_NAME, "/form")
            .header("Origin", &origin)
            .body(b"x=1")
    };
    for origin in [
        format!("https://{CONTENT_HOST}"),
        format!("http://{CONTENT_HOST}:8080"),
    ] {
        let refused = post(origin.clone()).send(hub.addr).await;
        assert_eq!(refused.status, 403, "{origin}");
        assert_eq!(refused.json()["code"], "auth.origin_refused");
    }
    assert!(upstream.seen().is_empty());
    let own = post(format!("https://{DOMAIN_NAME}")).send(hub.addr).await;
    assert_eq!(own.status, 200, "{}", own.text());
}
