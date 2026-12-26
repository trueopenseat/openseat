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

/// A route that computes the cookie's value as Traefik's would be (stage
/// 6, piece 6.3-C; C63): a fixed value per node, and none for a node it
/// does not know. `moving` stands for a draining node.
struct Computed {
    values: Vec<(&'static str, &'static str)>,
    moving: std::sync::Mutex<Option<openseat_proxy::elsewhere::Moving>>,
    /// The spaces the route was asked about; a space kept on one node
    /// (`one`) is never moved.
    asked: std::sync::Mutex<Vec<openseat_types::id::SpaceId>>,
    one: std::sync::Mutex<Option<openseat_types::id::SpaceId>>,
}

impl Computed {
    fn new(moving: Option<(&str, &str)>) -> std::sync::Arc<Computed> {
        std::sync::Arc::new(Computed {
            values: vec![("node-b", "fe7ede2e879baccb")],
            moving: std::sync::Mutex::new(moving.map(|(own, to)| {
                openseat_proxy::elsewhere::Moving {
                    own: own.to_owned(),
                    to: to.to_owned(),
                }
            })),
            asked: std::sync::Mutex::new(Vec::new()),
            one: std::sync::Mutex::new(None),
        })
    }
}

impl openseat_proxy::elsewhere::BalancerRoute for Computed {
    fn value_for<'a>(
        &'a self,
        holder: &'a str,
    ) -> openseat_types::ports::PortFuture<'a, Option<String>> {
        let found = self
            .values
            .iter()
            .find(|(node, _)| *node == holder)
            .map(|(_, value)| (*value).to_owned());
        Box::pin(async move { found })
    }

    fn moving_new(
        &self,
        space: openseat_types::id::SpaceId,
    ) -> openseat_types::ports::PortFuture<'_, Option<openseat_proxy::elsewhere::Moving>> {
        self.asked.lock().unwrap().push(space);
        let moving = if *self.one.lock().unwrap() == Some(space) {
            None
        } else {
            self.moving.lock().unwrap().clone()
        };
        Box::pin(async move { moving })
    }
}

#[tokio::test]
async fn a_page_is_sent_to_the_holder_with_the_value_the_route_computes() {
    let hub = held_hub(named()).await;
    hub.proxy.route_with(Computed::new(None));
    let reply = get(HOST, "/report").browser().send(hub.addr).await;
    assert_eq!(reply.status, 307, "{}", reply.text());
    assert_eq!(
        reply.header("location"),
        Some("https://sales.apps.example.com/report")
    );
    assert_eq!(
        reply.set_cookie(COOKIE),
        Some("SERVERID=fe7ede2e879baccb; Path=/; Secure; HttpOnly; SameSite=Lax")
    );
}

#[tokio::test]
async fn a_holder_whose_value_is_not_known_is_refused_with_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let slots = StubSlots::new(|_| Plan::Held("node-c".to_owned()));
    let hub = serve(slots, named(), true, dir).await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    hub.proxy.route_with(Computed::new(None));
    let reply = get(HOST, "/").browser().send(hub.addr).await;
    assert_eq!(reply.status, 503, "{}", reply.text());
    assert_eq!(reply.header("x-openseat-held-by"), Some("node-c"));
    assert!(reply.set_cookie(COOKIE).is_none());
}

async fn served_hub(moving: Option<(&str, &str)>) -> (Hub, Upstream) {
    let (hub, upstream, _) = served_hub_with(moving).await;
    (hub, upstream)
}

async fn served_hub_with(
    moving: Option<(&str, &str)>,
) -> (Hub, Upstream, std::sync::Arc<Computed>) {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let hub = serve(slots, named(), true, dir).await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let route = Computed::new(moving);
    hub.proxy.route_with(route.clone());
    (hub, upstream, route)
}

#[tokio::test]
async fn a_draining_node_sends_a_new_browser_to_an_active_node_and_keeps_its_own() {
    let (hub, _upstream) = served_hub(Some(("aaaa000000000001", "bbbb000000000002"))).await;
    // A browser without this node's value: a new one, which Traefik sent
    // here because the node still answers its health check.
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
        Some("SERVERID=bbbb000000000002; Path=/; Secure; HttpOnly; SameSite=Lax")
    );
    assert!(reply.set_cookie("openseat_elsewhere").is_some());
    assert_eq!(hub.slots.requests.lock().unwrap().len(), 0);
    // One with a stale value of another replica is new here too.
    let stale = get(HOST, "/")
        .browser()
        .cookie("SERVERID=cccc000000000003")
        .send(hub.addr)
        .await;
    assert_eq!(stale.status, 307, "{}", stale.text());

    // A browser that carries this node's own value stays.
    let own = get(HOST, "/")
        .browser()
        .cookie("SERVERID=aaaa000000000001")
        .send(hub.addr)
        .await;
    assert_eq!(own.status, 200, "{}", own.text());
    // So does what is not a page (its page came before it), and a
    // browser that was just moved and came back: no second move.
    let data = get(HOST, "/data").send(hub.addr).await;
    assert_eq!(data.status, 200, "{}", data.text());
    let back = get(HOST, "/")
        .browser()
        .cookie("openseat_elsewhere=1")
        .send(hub.addr)
        .await;
    assert_eq!(back.status, 200, "{}", back.text());
}

#[tokio::test]
async fn a_node_that_does_not_drain_moves_no_browser() {
    let (hub, _upstream) = served_hub(None).await;
    let reply = get(HOST, "/").browser().send(hub.addr).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(reply.set_cookie(COOKIE).is_none());
}

#[tokio::test]
async fn a_draining_node_asks_about_the_space_and_moves_none_kept_on_one_node() {
    let (hub, _upstream, route) =
        served_hub_with(Some(("aaaa000000000001", "bbbb000000000002"))).await;
    let space = hub.resolver.add("held");
    hub.access.public.lock().unwrap().insert(space);
    *route.one.lock().unwrap() = Some(space);
    // A space kept on one node: the request goes on to the slot, where the
    // holder serves it (this node) or redirects to the holder.
    let reply = get("held.apps.example.com", "/")
        .browser()
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(reply.set_cookie(COOKIE).is_none());
    assert_eq!(route.asked.lock().unwrap().as_slice(), &[space]);
    // Another space is moved.
    let other = get(HOST, "/").browser().send(hub.addr).await;
    assert_eq!(other.status, 307, "{}", other.text());
}

/// A space whose owner is not known goes to no node: a node that drains sends
/// no browser away from it, and no slot is asked for.
#[tokio::test]
async fn a_space_owned_elsewhere_gets_the_error_page_and_no_redirect() {
    let (hub, _upstream) = served_hub(Some(("aaaa000000000001", "bbbb000000000002"))).await;
    hub.resolver.change("sales", |route| route.elsewhere = true);
    let reply = get(HOST, "/report").browser().send(hub.addr).await;
    assert_eq!(reply.status, 503, "{}", reply.text());
    assert_eq!(reply.header("location"), None);
    assert!(reply.set_cookie(COOKIE).is_none());
    assert_eq!(reply.header("x-openseat-held-by"), None);
    assert!(
        reply.text().contains("an owner this node cannot read"),
        "{}",
        reply.text()
    );
    assert_eq!(hub.slots.requests.lock().unwrap().len(), 0);
}
