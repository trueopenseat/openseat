//! A node that does not hold a space sends a browser to the holder, or
//! refuses (stage 5, C75, C98, C110).

mod common;

use common::*;
use openseat_proxy::ProxyConfig;

const COOKIE: &str = "SERVERID";

async fn held_hub(config: ProxyConfig) -> Hub {
    let dir = tempfile::tempdir().unwrap();
    let slots = StubSlots::new(|_| Plan::Held("node-b".to_owned()));
    let hub = serve(slots, config, true, dir).await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    hub
}

fn named() -> ProxyConfig {
    ProxyConfig {
        balancer_cookie: Some(COOKIE.to_owned()),
        ..ProxyConfig::new(DOMAIN)
    }
}

const HOST: &str = "sales.apps.example.com";

#[tokio::test]
async fn a_page_is_sent_to_the_holder_with_the_balancer_cookie() {
    let hub = held_hub(named()).await;
    let reply = get(HOST, "/report?year=2026")
        .browser()
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 307, "{}", reply.text());
    assert_eq!(
        reply.header("location"),
        Some("https://sales.apps.example.com/report?year=2026")
    );
    assert_eq!(
        reply.set_cookie(COOKIE),
        Some("SERVERID=node-b; Path=/; Secure; HttpOnly; SameSite=Lax")
    );
    let loop_cookie = reply.set_cookie("openseat_elsewhere").unwrap();
    assert!(loop_cookie.contains("Max-Age="), "{loop_cookie}");
}

#[tokio::test]
async fn forwarded_headers_change_neither_the_address_nor_the_cookie() {
    let hub = held_hub(ProxyConfig {
        trusted_proxies: vec!["127.0.0.1".parse().unwrap()],
        ..named()
    })
    .await;
    let reply = get(HOST, "/x")
        .browser()
        .header("X-Forwarded-Proto", "http")
        .header("X-Forwarded-Port", "8080")
        .header("X-Forwarded-Prefix", "/evil")
        .header("X-Forwarded-For", "203.0.113.9")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 307, "{}", reply.text());
    assert_eq!(
        reply.header("location"),
        Some("https://sales.apps.example.com/x")
    );
    assert_eq!(
        reply.set_cookie(COOKIE),
        Some("SERVERID=node-b; Path=/; Secure; HttpOnly; SameSite=Lax")
    );
}

#[tokio::test]
async fn a_second_arrival_is_refused_and_not_sent_again() {
    let hub = held_hub(named()).await;
    let reply = get(HOST, "/")
        .browser()
        .cookie("openseat_elsewhere=1")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 503);
    assert_eq!(reply.header("x-openseat-held-by"), Some("node-b"));
    assert!(reply.set_cookie(COOKIE).is_none());
}

#[tokio::test]
async fn what_is_not_a_page_or_has_no_cookie_name_is_refused_with_the_holder() {
    let hub = held_hub(named()).await;
    let api = get(HOST, "/data").send(hub.addr).await;
    assert_eq!(api.status, 503);
    assert_eq!(api.header("x-openseat-held-by"), Some("node-b"));
    assert_eq!(api.json()["code"], "node.space_elsewhere");

    let unnamed = held_hub(ProxyConfig::new(DOMAIN)).await;
    let page = get(HOST, "/").browser().send(unnamed.addr).await;
    assert_eq!(page.status, 503);
    assert_eq!(page.header("x-openseat-held-by"), Some("node-b"));

    // Path mode: spaces share a host, no cookie of one may move another.
    let dir = tempfile::tempdir().unwrap();
    let slots = StubSlots::new(|_| Plan::Held("node-b".to_owned()));
    let shared = serve(
        slots,
        ProxyConfig {
            balancer_cookie: Some(COOKIE.to_owned()),
            ..ProxyConfig::host_mode("apps.example-apps.com")
        },
        true,
        dir,
    )
    .await;
    let space = shared.resolver.add("sales");
    shared.access.public.lock().unwrap().insert(space);
    let page = get("apps.example-apps.com", "/s/sales/")
        .browser()
        .send(shared.addr)
        .await;
    assert_eq!(page.status, 503, "{}", page.text());
    assert_eq!(page.header("x-openseat-held-by"), Some("node-b"));
}

#[tokio::test]
async fn an_application_cannot_set_the_balancer_cookie() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let hub = serve(slots, named(), true, dir).await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let reply = get(HOST, "/balancer-cookies").send(hub.addr).await;
    assert_eq!(reply.status, 200);
    let sent = reply.headers("set-cookie");
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent.iter().any(|c| c.starts_with("SERVERIDX=kept")));
    assert!(sent.iter().any(|c| c.starts_with("other=kept")));

    // The same in path mode, where an application's cookies are moved
    // to its own path: the balancer's name is still not its to set.
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let shared = serve(
        slots,
        ProxyConfig {
            balancer_cookie: Some(COOKIE.to_owned()),
            ..ProxyConfig::host_mode("apps.example-apps.com")
        },
        true,
        dir,
    )
    .await;
    let space = shared.resolver.add("sales");
    shared.access.public.lock().unwrap().insert(space);
    let reply = get("apps.example-apps.com", "/s/sales/balancer-cookies")
        .send(shared.addr)
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let sent = reply.headers("set-cookie");
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(
        sent.iter().any(|c| c.starts_with("SERVERIDX=kept")),
        "{sent:?}"
    );
    assert!(sent.iter().any(|c| c.starts_with("other=kept")), "{sent:?}");
    assert!(!sent.iter().any(|c| c.starts_with("SERVERID=")), "{sent:?}");

    // With no name configured, nothing is removed.
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let hub = serve(slots, ProxyConfig::new(DOMAIN), true, dir).await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let reply = get(HOST, "/balancer-cookies").send(hub.addr).await;
    assert!(reply.headers("set-cookie").len() >= 4);
}
