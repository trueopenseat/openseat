//! The development mode `same-origin`: every space is served on the Hub's
//! own host, under `/s/<space>/`.

mod common;

use common::*;
use openseat_proxy::ProxyConfig;
use openseat_types::id::UserId;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const HUB: &str = "hub.example.com";
const CONTENT: &str = "__Secure-openseat_content";
const ROUTE: &str = "__Secure-openseat_route";
const STATE: &str = "__Secure-openseat_state";

async fn hub() -> (Hub, Upstream) {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let hub = serve(slots, ProxyConfig::same_origin(HUB), true, dir).await;
    (hub, upstream)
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
async fn the_content_session_flow_runs_under_the_space_s_path_and_the_instance_sees_its_own_root() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let alice = UserId::new();
    hub.access.grants.lock().unwrap().insert((alice, space));
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));

    let first = get(HUB, "/s/sales/report?tab=2")
        .browser()
        .send(hub.addr)
        .await;
    assert_eq!(first.status, 302, "{}", first.text());
    let state_cookie = first.set_cookie(STATE).expect("a state cookie");
    assert!(
        state_cookie.ends_with("; HttpOnly; Secure; SameSite=Lax; Path=/s/sales/; Max-Age=600"),
        "{state_cookie}"
    );
    let state = cookie_value(state_cookie).to_owned();
    // The flow remembers the whole path, so that the way back is known.
    assert_eq!(
        hub.access.flows.lock().unwrap()[&state],
        (generated(space), "/s/sales/report?tab=2".to_owned())
    );
    assert!(upstream.seen().is_empty());

    let callback = get(
        HUB,
        &format!("/s/sales/.openseat/callback?code={GOOD_CODE}&state={state}"),
    )
    .browser()
    .cookie(&format!("{STATE}={state}"))
    .send(hub.addr)
    .await;
    assert_eq!(callback.status, 302, "{}", callback.text());
    assert_eq!(callback.header("location"), Some("/s/sales/report?tab=2"));
    let session_cookie = callback.set_cookie(CONTENT).expect("a content session");
    assert!(
        session_cookie.ends_with("; HttpOnly; Secure; SameSite=Lax; Path=/s/sales/"),
        "{session_cookie}"
    );
    let cleared = callback.set_cookie(STATE).expect("the state is cleared");
    assert!(cleared.ends_with("Path=/s/sales/; Max-Age=0"), "{cleared}");
    assert!(upstream.seen().is_empty(), "the callback is not forwarded");

    let session = cookie_value(session_cookie);
    let page = get(HUB, "/s/sales/report?tab=2")
        .browser()
        .cookie(&format!(
            "{CONTENT}={session}; __Host-openseat_session=the-hub-s-own; theme=dark"
        ))
        .send(hub.addr)
        .await;
    assert_eq!(page.status, 200, "{}", page.text());
    assert_eq!(page.text(), "hello from a");
    let seen = upstream.last();
    // The prefix is removed and stated; the Hub's cookies are not passed.
    assert_eq!(seen.request_line(), "GET /report?tab=2 HTTP/1.1");
    assert_eq!(seen.headers("x-forwarded-prefix"), ["/s/sales"]);
    assert_eq!(seen.header("x-forwarded-host").as_deref(), Some(HUB));
    assert_eq!(seen.header("cookie").as_deref(), Some("theme=dark"));
    assert_eq!(seen.header("x-openseat-user").as_deref(), Some("alice"));
}

#[tokio::test]
async fn a_session_or_a_flow_of_one_space_is_worth_nothing_at_another_space_s_path() {
    let (hub, upstream) = hub().await;
    let sales = hub.resolver.add("sales");
    let other = hub.resolver.add("other");
    let (alice, session) = hub.access.signed_in("alice", sales);
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));

    // A browser never sends the cookie there; a client that does gains
    // nothing by it: there it is no session.
    let reply = get(HUB, "/s/other/")
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 401, "{}", reply.text());
    assert_eq!(reply.json()["code"], "auth.invalid_credentials");

    // A flow begun for `sales` cannot be finished at `other`.
    let first = get(HUB, "/s/sales/").browser().send(hub.addr).await;
    let state = cookie_value(first.set_cookie(STATE).unwrap()).to_owned();
    hub.access.grants.lock().unwrap().insert((alice, other));
    let stolen = get(
        HUB,
        &format!("/s/other/.openseat/callback?code={GOOD_CODE}&state={state}"),
    )
    .browser()
    .cookie(&format!("{STATE}={state}"))
    .send(hub.addr)
    .await;
    assert_eq!(stolen.status, 302, "{}", stolen.text());
    assert_eq!(
        stolen.header("location"),
        Some("/s/other/.openseat/refused")
    );
    assert!(stolen.set_cookie(CONTENT).is_none());
    let told = get(HUB, "/s/other/.openseat/refused")
        .browser()
        .send(hub.addr)
        .await;
    assert_eq!(told.status, 403, "{}", told.text());
    assert!(upstream.seen().is_empty());
}

#[tokio::test]
async fn a_return_path_outside_the_space_is_replaced_by_the_space_s_front_page() {
    let (hub, _upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let alice = UserId::new();
    hub.access.grants.lock().unwrap().insert((alice, space));
    *hub.access.flow_user.lock().unwrap() = Some((alice, "alice".to_owned()));
    for (n, path) in [
        "/auth/signin",
        "/s/other/",
        "/s/sales/../other/",
        "/s/sales/%2E%2e/other/",
        "/",
    ]
    .into_iter()
    .enumerate()
    {
        // What a flow would hold if a path of another space got into it.
        let state = format!("planted-{n}");
        hub.access
            .flows
            .lock()
            .unwrap()
            .insert(state.clone(), (generated(space), path.to_owned()));
        let callback = get(
            HUB,
            &format!("/s/sales/.openseat/callback?code={GOOD_CODE}&state={state}"),
        )
        .browser()
        .cookie(&format!("{STATE}={state}"))
        .send(hub.addr)
        .await;
        assert_eq!(callback.status, 302, "{path}: {}", callback.text());
        assert_eq!(callback.header("location"), Some("/s/sales/"), "{path}");
    }
}

#[tokio::test]
async fn only_paths_under_the_prefix_on_the_hub_s_host_reach_a_space() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);

    // The front page is `<prefix>/`: relative links must stay inside.
    let bare = get(HUB, "/s/sales?x=1").send(hub.addr).await;
    assert_eq!(bare.status, 308);
    assert_eq!(bare.header("location"), Some("/s/sales/?x=1"));
    let front = get(HUB, "/s/sales/").send(hub.addr).await;
    assert_eq!(front.status, 200);
    assert_eq!(upstream.last().request_line(), "GET / HTTP/1.1");
    // The host may carry a port, and its letters any case.
    let cased = get("HUB.example.com:8443", "/s/sales/x")
        .send(hub.addr)
        .await;
    assert_eq!(cased.status, 200);
    let forwarded = upstream.seen().len();

    for target in [
        "/s/nobody/",
        "/s/Sales/",
        "/s/%73ales/",
        "/s/sales%2f/",
        "/s/.openseat/callback",
        "/s/",
        "/s",
        "/",
        "/api/v1/meta",
        "/sales/",
    ] {
        let reply = get(HUB, target).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{target}");
        assert_eq!(reply.json()["code"], "request.not_found", "{target}");
    }
    // In this mode no other host is served, least of all a space's name.
    for host in [
        "sales.hub.example.com",
        "sales.apps.example.com",
        "evil.net",
    ] {
        let reply = get(host, "/s/sales/").send(hub.addr).await;
        assert_eq!(reply.status, 421, "{host}");
    }
    assert_eq!(upstream.seen().len(), forwarded);

    // A dot segment is refused before any space is looked for: it would
    // not change which space answers, but the application, or a server
    // before it, could read it as another path, `/.openseat/` among them.
    let private = hub.resolver.add("private");
    let before = upstream.seen().len();
    let dotted = get(HUB, "/s/sales/../private/").send(hub.addr).await;
    assert_eq!(dotted.status, 400);
    assert_eq!(upstream.seen().len(), before);
    let direct = get(HUB, "/s/private/").send(hub.addr).await;
    assert_eq!(direct.status, 401);
    let _ = private;
}

#[tokio::test]
async fn the_reserved_path_is_under_each_space_s_prefix_and_never_forwarded() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    for target in [
        "/s/sales/.openseat",
        "/s/sales/.openseat/",
        "/s/sales/.openseat/anything",
    ] {
        let reply = get(HUB, target).send(hub.addr).await;
        assert_eq!(reply.status, 404, "{target}");
    }
    assert!(upstream.seen().is_empty());
    // Deeper, the name is the application's.
    let reply = get(HUB, "/s/sales/a/.openseat/callback")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn an_application_s_cookies_are_limited_to_its_path_and_the_hub_s_names_stay_the_hub_s() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let socket = upstream.socket.clone();
    let slots = StubSlots::new(move |_| Plan::Grant {
        socket: socket.clone(),
        routing: Some("to-a".to_owned()),
    });
    let hub = serve(slots, ProxyConfig::same_origin(HUB), true, dir).await;
    let space = hub.resolver.add("sales");
    let (_, session) = hub.access.signed_in("alice", space);

    let reply = get(HUB, "/s/sales/cookies")
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    let mut cookies = reply.headers("set-cookie");
    cookies.sort_unstable();
    assert_eq!(
        cookies,
        [
            "__Secure-openseat_route=to-a; HttpOnly; Secure; SameSite=Lax; Path=/s/sales/",
            "app=1; Path=/s/sales/; HttpOnly",
            "plain=2",
        ]
    );
    assert!(reply.set_cookie(ROUTE).is_some());
    assert_eq!(hub.slots.held(), 0);
}

#[tokio::test]
async fn a_request_from_a_page_of_another_site_is_refused_under_a_path_too() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    for origin in ["https://evil.net", "https://sales.hub.example.com", "null"] {
        let reply = call("POST", HUB, "/s/sales/items")
            .header("Origin", origin)
            .body(b"x")
            .send(hub.addr)
            .await;
        assert_eq!(reply.status, 403, "{origin}");
        assert_eq!(reply.json()["code"], "auth.origin_refused");
    }
    assert!(upstream.seen().is_empty());
    // The space's own origin is the Hub's: what this mode gives up is
    // that every other space has that origin too.
    let reply = call("POST", HUB, "/s/sales/items")
        .header("Origin", "https://hub.example.com")
        .body(b"x")
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(upstream.last().request_line(), "POST /items HTTP/1.1");
}

#[tokio::test]
async fn a_websocket_under_a_path_reaches_the_instance_at_the_path_inside_the_space() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    let request = format!(
        "GET /s/sales/websocket/ HTTP/1.1\r\nHost: {HUB}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\nOrigin: https://{HUB}\r\n\r\n"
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
    assert!(hub.slots.granted.load(Ordering::SeqCst) >= 1);
}
