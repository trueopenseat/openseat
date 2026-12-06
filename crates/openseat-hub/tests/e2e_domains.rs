//! Custom domains for real (acceptance gate G-1 of stage 2b): the
//! `openseat-hub` binary with the testing-only `process` backend and the
//! `openseat` CLI.
//!
//! Most spaces here are never deployed: a request that reaches a space
//! that has nothing running is answered `404` with `space.not_deployed`,
//! and that answer shows that the request was routed to the space. A
//! refusal before the space is `421`, or `404` with `request.not_found`.
//! The tests that deploy a fixture need uv, Python at
//! `/usr/local/bin/python3`, and a network that reaches `pypi.org` and
//! `files.pythonhosted.org`.
//!
//! Certificates are made by the tests. Names are never looked up: the
//! clients connect to `127.0.0.1` and name the host themselves, in the
//! TLS handshake and in `Host`.

mod common;

use common::{
    ADMIN_PASSWORD, CONTENT_DOMAIN, HUB_HOST, Hub, Jar, PYTHON, Ran, Reply, cli_command, exchange,
    find_uv, http, project, python_version, run,
};
use futures_util::{SinkExt, StreamExt};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const ALICE_PASSWORD: &str = "alice has a long password";
const SUFFIX: &str = "apps.example.org";
const SALES: &str = "sales.apps.example.org";
const SPACE: &str = "sales-report";
const CONTENT_HOST: &str = "content.test";

/// The `[server]` and `[content]` of a plain-HTTP Hub on `port` whose
/// custom domains arrive through a proxy at `127.0.0.1` that ends TLS.
fn behind_proxy(dir: &Path, port: u16, content: &str) -> String {
    let root = dir.display();
    format!(
        "[server]\nhub_host = \"{HUB_HOST}\"\nlisten = \"127.0.0.1:{port}\"\n\
         data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
         allow_insecure_cookies = true\ntrusted_proxies = [\"127.0.0.1\"]\n\n\
         [content]\n{content}\ncustom_domains = [\"{SUFFIX}\"]\n\
         tls_terminated_upstream = true\n\n{}",
        tail()
    )
}

/// What lifts the safeguards of the `process` backend (C50, C67): the
/// configurations here name TLS keys and integrations.
const SAFEGUARDS: &str = "\n[safeguards]\nallow_unprotected = true\n";

/// What every configuration here ends with.
fn tail() -> String {
    format!(
        "[tools]\nuv = \"{}\"\n\n\
         [[interpreters.python]]\nversion = \"{}\"\npath = \"{PYTHON}\"\n\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{SAFEGUARDS}",
        find_uv().display(),
        python_version(),
    )
}

fn add_user(hub: &Hub, name: &str, role: &str, password: &str) {
    let made = hub
        .cli(
            "admin",
            None,
            &["--json", "admin", "users", "create", name, "--role", role],
            None,
        )
        .ok();
    let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
    let otp = user["one_time_password"].as_str().unwrap();
    hub.login(name, name, otp, Some(password), false).ok();
}

/// Starts a plain-HTTP Hub with an administrator and Alice, a publisher
/// who owns the space `sales-report`.
fn started(mut hub: Hub) -> Hub {
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    add_user(&hub, "alice", "publisher", ALICE_PASSWORD);
    let made = hub.api(
        "POST",
        "/api/v1/spaces",
        Some(&hub.token("alice")),
        Some(&format!("{{\"name\":\"{SPACE}\",\"type\":\"fastapi\"}}")),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    hub
}

fn add_domain(hub: &Hub, space: &str, value: &str, token: &str) -> Reply {
    hub.api(
        "POST",
        &format!("/api/v1/spaces/{space}/addresses"),
        Some(token),
        Some(&format!("{{\"value\":\"{value}\",\"kind\":\"domain\"}}")),
    )
}

fn addresses(hub: &Hub, space: &str, token: &str) -> Vec<serde_json::Value> {
    let reply = hub.api(
        "GET",
        &format!("/api/v1/spaces/{space}/addresses"),
        Some(token),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json().as_array().unwrap().clone()
}

fn code_of(reply: &Reply) -> String {
    reply.json()["code"].as_str().unwrap_or_default().to_owned()
}

/// A request for a custom domain as the proxy in front sends it: from a
/// trusted peer, for a browser that used HTTPS.
fn via_proxy(hub: &Hub, host: &str, path: &str, jar: &Jar) -> Reply {
    let cookie = jar.header();
    let mut headers = vec![("Accept", "text/html"), ("X-Forwarded-Proto", "https")];
    if !cookie.is_empty() {
        headers.push(("Cookie", &cookie));
    }
    http(hub.port, "GET", host, path, &headers, None)
}

/// A connection to the Hub from another loopback address than the trusted
/// proxy's.
fn connect_from(local: &str, port: u16) -> TcpStream {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let stream = runtime.block_on(async {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(format!("{local}:0").parse().unwrap()).unwrap();
        socket
            .connect(format!("127.0.0.1:{port}").parse().unwrap())
            .await
            .unwrap()
            .into_std()
            .unwrap()
    });
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    stream
}

/// The cookie a `Set-Cookie` line of the answer sets, whole.
fn set_cookie<'a>(reply: &'a Reply, name: &str) -> Option<&'a str> {
    reply
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.as_str())
        .find(|v| v.starts_with(&format!("{name}=")))
}

/// Walks the content-session flow at a custom domain behind the proxy:
/// the domain sends the browser to the Hub, the Hub sends it back with a
/// code in a redirect, and the domain sets its content session. Returns
/// the domain's cookies and its answer to `/` with them.
fn sign_in_at_domain(hub: &Hub, domain: &str, hub_jar: &Jar) -> (Jar, Reply) {
    let mut jar = Jar::default();
    let first = via_proxy(hub, domain, "/", &jar);
    assert_eq!(first.status, 302, "{}", first.text());
    let state = set_cookie(&first, "__Host-openseat_state").expect("a state cookie");
    assert!(
        state.contains("Secure") && state.contains("Path=/"),
        "{state}"
    );
    jar.take(&first);
    let to_hub = first.header("location").unwrap().to_owned();
    let hub_path = to_hub
        .strip_prefix(&hub.hub_origin())
        .unwrap_or_else(|| panic!("the redirect leaves the Hub: {to_hub}"));
    let second = http(
        hub.port,
        "GET",
        &hub.hub_host(),
        hub_path,
        &[("Accept", "text/html"), ("Cookie", &hub_jar.header())],
        None,
    );
    // The code comes back in a redirect to the domain, in every mode.
    assert_eq!(second.status, 302, "{}", second.text());
    let back = second.header("location").unwrap().to_owned();
    assert!(back.contains(&format!("://{domain}")), "{back}");
    let callback = &back[back.find("/.openseat/callback?").expect("a callback")..];
    let third = via_proxy(hub, domain, callback, &jar);
    assert_eq!(third.status, 302, "{}", third.text());
    let session = set_cookie(&third, "__Host-openseat_content").expect("a content session");
    assert!(
        session.contains("HttpOnly") && session.contains("Secure") && session.contains("Path=/"),
        "{session}"
    );
    jar.take(&third);
    // The landing page, asked for as an API client does, so that the
    // answer is the JSON of the error.
    let landed = http(
        hub.port,
        "GET",
        domain,
        third.header("location").unwrap(),
        &[("X-Forwarded-Proto", "https"), ("Cookie", &jar.header())],
        None,
    );
    (jar, landed)
}

// ------------------------------------------------------ who may attach

#[test]
fn an_owner_attaches_a_name_under_a_listed_suffix_and_nothing_else() {
    let hub = started(Hub::with_config(|dir, port| {
        behind_proxy(
            dir,
            port,
            &format!("mode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\""),
        )
    }));
    let alice = hub.token("alice");

    // The CLI attaches it, with the kind `domain`.
    let added = hub
        .cli(
            "alice",
            None,
            &["addresses", "add", SPACE, SALES, "--domain"],
            None,
        )
        .ok();
    assert!(added.stdout.contains(SALES), "{}", added.all());
    // Behind a proxy that ends TLS, the Hub cannot see certificates: the
    // domain counts as served.
    let listed = addresses(&hub, SPACE, &alice);
    let domain = listed.iter().find(|a| a["value"] == SALES).unwrap();
    assert_eq!(domain["kind"], "domain");
    assert_eq!(domain["certificate"], true);
    assert_eq!(domain["primary"], false);
    // The other addresses carry no certificate state, as before.
    let generated = listed.iter().find(|a| a["value"] == SPACE).unwrap();
    assert!(generated.get("certificate").is_none(), "{generated}");

    // What the rules refuse, with the exact status and code.
    let refused = [
        ("Sales.apps.example.org", 400, "address.invalid_domain"),
        ("*.apps.example.org", 400, "address.invalid_domain"),
        ("localhost", 400, "address.invalid_domain"),
        // Under the Hub host, `localhost` here.
        ("a.localhost", 400, "address.invalid_domain"),
        // Under the content domain.
        ("x.apps.test", 400, "address.invalid_domain"),
        ("apps.example.org", 403, "address.domain_not_allowed"),
        ("sales.example.org", 403, "address.domain_not_allowed"),
        // The suffix, but not at a label boundary.
        ("badapps.example.org", 403, "address.domain_not_allowed"),
        ("a.other.com", 403, "address.domain_not_allowed"),
        ("www.apps.example.org", 403, "address.domain_not_allowed"),
        ("hub.apps.example.org", 403, "address.domain_not_allowed"),
        (SALES, 409, "conflict.address_taken"),
    ];
    for (value, status, code) in refused {
        let reply = add_domain(&hub, SPACE, value, &alice);
        assert_eq!(reply.status, status, "{value}: {}", reply.text());
        assert_eq!(code_of(&reply), code, "{value}");
    }
    // Each is refused for its own reason.
    for (value, reason) in [
        ("a.localhost", "the Hub's own host"),
        ("x.apps.test", "under the content domain"),
        ("badapps.example.org", "not under a suffix"),
    ] {
        let reply = add_domain(&hub, SPACE, value, &alice);
        assert!(reply.text().contains(reason), "{value}: {}", reply.text());
    }
    // Another space cannot take the name either.
    let other = hub.api(
        "POST",
        "/api/v1/spaces",
        Some(&alice),
        Some("{\"name\":\"other\",\"type\":\"fastapi\"}"),
    );
    assert_eq!(other.status, 201, "{}", other.text());
    let taken = add_domain(&hub, "other", SALES, &alice);
    assert_eq!(taken.status, 409);
    assert_eq!(code_of(&taken), "conflict.address_taken");

    // Three domains at most; the fourth is refused.
    for value in ["b.apps.example.org", "c.apps.example.org"] {
        assert_eq!(add_domain(&hub, SPACE, value, &alice).status, 201);
    }
    let fourth = add_domain(&hub, SPACE, "d.apps.example.org", &alice);
    assert_eq!(fourth.status, 409, "{}", fourth.text());
    assert_eq!(code_of(&fourth), "conflict.address_limit");
    assert!(fourth.text().contains("limits.domains_per_space"));
    // Aliases are counted apart, and a client that sends no kind adds an
    // alias, as before.
    let alias = hub.api(
        "POST",
        &format!("/api/v1/spaces/{SPACE}/addresses"),
        Some(&alice),
        Some("{\"value\":\"shop\"}"),
    );
    assert_eq!(alias.status, 201, "{}", alias.text());
    assert_eq!(alias.json()["kind"], "alias");

    // Attaching and removing are events that name the caller.
    let removed = hub
        .cli(
            "alice",
            None,
            &["addresses", "remove", SPACE, "c.apps.example.org"],
            None,
        )
        .ok();
    assert!(removed.stdout.contains("no longer"), "{}", removed.all());
    let events = hub.api(
        "GET",
        &format!("/api/v1/spaces/{SPACE}/events?limit=200"),
        Some(&alice),
        None,
    );
    assert_eq!(events.status, 200, "{}", events.text());
    let events = events.json();
    let items = events["items"].as_array().unwrap();
    let of = |kind: &str, value: &str| {
        items
            .iter()
            .find(|e| e["kind"] == kind && e["detail"]["address"] == value)
            .unwrap_or_else(|| panic!("no {kind} for {value}: {items:?}"))
            .clone()
    };
    let added = of("space.address_added", SALES);
    assert_eq!(added["actor"], "alice");
    assert_eq!(added["detail"]["kind"], "domain");
    let removed = of("space.address_removed", "c.apps.example.org");
    assert_eq!(removed["actor"], "alice");
    assert_eq!(removed["detail"]["kind"], "domain");
}

#[test]
fn custom_domains_off_or_for_administrators_only_refuse_an_owner() {
    for (setting, admin_may) in [("\"off\"", false), ("\"admin\"", true)] {
        let hub = started(Hub::with_content(&format!(
            "mode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\ncustom_domains = {setting}\n"
        )));
        let refused = add_domain(&hub, SPACE, SALES, &hub.token("alice"));
        assert_eq!(refused.status, 403, "{setting}: {}", refused.text());
        assert_eq!(code_of(&refused), "address.domain_not_allowed");
        let by_admin = add_domain(&hub, SPACE, SALES, &hub.token("admin"));
        if admin_may {
            assert_eq!(by_admin.status, 201, "{}", by_admin.text());
            assert_eq!(by_admin.json()["kind"], "domain");
            // Under `admin` no suffix applies; the reserved labels are for
            // owners under a suffix list.
            let www = add_domain(&hub, SPACE, "www.example.net", &hub.token("admin"));
            assert_eq!(www.status, 201, "{}", www.text());
        } else {
            assert_eq!(by_admin.status, 403, "{}", by_admin.text());
            assert_eq!(code_of(&by_admin), "address.domain_not_allowed");
        }
    }
}

// ------------------------------------------- serving behind a TLS proxy

#[test]
fn behind_a_tls_proxy_a_domain_is_served_to_trusted_peers_only_with_a_session_of_its_own() {
    let hub = started(Hub::with_config(|dir, port| {
        behind_proxy(
            dir,
            port,
            &format!("mode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\""),
        )
    }));
    let alice = hub.token("alice");
    assert_eq!(add_domain(&hub, SPACE, SALES, &alice).status, 201);

    // From the trusted proxy the space is found by `Host`, and the
    // content-session flow returns to the domain.
    let hub_jar = hub.browser_sign_in("alice", ALICE_PASSWORD);
    let (jar, landed) = sign_in_at_domain(&hub, SALES, &hub_jar);
    assert_eq!(landed.status, 404, "{}", landed.text());
    assert_eq!(code_of(&landed), "space.not_deployed");

    // The session is the domain's: at the space's own name, presented
    // over HTTPS as a browser would if it sent it there, it counts as no
    // session, and the browser is sent to sign in for that address.
    let elsewhere = via_proxy(&hub, &hub.space_host(SPACE), "/", &jar);
    assert_eq!(elsewhere.status, 302, "{}", elsewhere.text());
    assert!(
        elsewhere
            .header("location")
            .unwrap()
            .starts_with(&format!("{}/auth/authorize?", hub.hub_origin())),
        "{:?}",
        elsewhere.header("location")
    );
    assert!(set_cookie(&elsewhere, "__Host-openseat_state").is_some());

    // From another peer the same request is not served.
    let mut stream = connect_from("127.0.0.2", hub.port);
    let stranger = exchange(
        &mut stream,
        "GET",
        SALES,
        "/",
        &[("Accept", "text/html"), ("Cookie", &jar.header())],
        None,
    );
    assert_eq!(stranger.status, 421, "{}", stranger.text());

    // A name that is no space's address, and a removed one, reach none.
    let unknown = via_proxy(&hub, "unknown.apps.example.org", "/", &Jar::default());
    assert_eq!(unknown.status, 421, "{}", unknown.text());
    let removed = hub.api(
        "DELETE",
        &format!("/api/v1/spaces/{SPACE}/addresses/{SALES}"),
        Some(&alice),
        None,
    );
    assert_eq!(removed.status, 204, "{}", removed.text());
    assert_eq!(via_proxy(&hub, SALES, "/", &jar).status, 421);
}

/// The code of an error answer, or its status for any other.
fn code_of_or_status(reply: &Reply) -> String {
    serde_json::from_slice::<serde_json::Value>(&reply.body)
        .ok()
        .and_then(|v| v["code"].as_str().map(str::to_owned))
        .unwrap_or_else(|| reply.status.to_string())
}

// ------------------------------------------------------------ host mode

#[test]
fn in_host_mode_a_space_with_a_domain_leaves_the_content_host_and_the_domain_becomes_primary() {
    let hub = started(Hub::with_config(|dir, port| {
        behind_proxy(
            dir,
            port,
            &format!("mode = \"host\"\nhost = \"{CONTENT_HOST}\""),
        )
    }));
    let alice = hub.token("alice");
    let alias = hub.api(
        "POST",
        &format!("/api/v1/spaces/{SPACE}/addresses"),
        Some(&alice),
        Some("{\"value\":\"shop\"}"),
    );
    assert_eq!(alias.status, 201, "{}", alias.text());
    let content = format!("{CONTENT_HOST}:{}", hub.port);
    let bearer = format!("Bearer {alice}");
    let at = |path: &str| {
        let reply = http(
            hub.port,
            "GET",
            &content,
            path,
            &[("Authorization", &bearer)],
            None,
        );
        (reply.status, code_of_or_status(&reply))
    };
    let before = (404, "space.not_deployed".to_owned());
    assert_eq!(at(&format!("/s/{SPACE}/")), before);
    assert_eq!(at("/shop/"), before);

    // The CLI says what will happen before it attaches.
    let added = hub
        .cli(
            "alice",
            None,
            &["addresses", "add", SPACE, SALES, "--domain"],
            None,
        )
        .ok();
    assert!(added.stderr.contains("answer 404"), "{}", added.all());
    assert!(
        added.stderr.contains("becomes its primary address"),
        "{}",
        added.all()
    );
    assert!(added.stdout.contains("primary address"), "{}", added.all());
    let listed = addresses(&hub, SPACE, &alice);
    let primary: Vec<_> = listed.iter().filter(|a| a["primary"] == true).collect();
    assert_eq!(primary.len(), 1, "{listed:?}");
    assert_eq!(primary[0]["value"], SALES);
    assert!(
        primary[0]["url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("http://{SALES}")),
        "{listed:?}"
    );

    // The content host no longer serves the space, at its name or alias.
    let gone = (404, "request.not_found".to_owned());
    for path in [
        format!("/s/{SPACE}/"),
        format!("/s/{SPACE}/x"),
        "/shop/".to_owned(),
        "/shop/x".to_owned(),
    ] {
        assert_eq!(at(&path), gone, "{path}");
    }
    // A second domain is not made primary.
    let second = add_domain(&hub, SPACE, "b.apps.example.org", &alice);
    assert_eq!(second.status, 201);
    assert_eq!(second.json()["primary"], false);

    // The content host is no origin of the space any more: a page of
    // another space there can neither send it a state-changing request nor
    // open a WebSocket at its domain. A page at its domain can.
    let content_origin = format!("http://{CONTENT_HOST}");
    let content_origin_port = format!("http://{content}");
    let from = |origin: &str, websocket: bool| {
        let mut headers = vec![
            ("X-Forwarded-Proto", "https"),
            ("Origin", origin),
            ("Authorization", bearer.as_str()),
        ];
        let (method, body): (_, Option<&[u8]>) = if websocket {
            headers.extend([
                ("Upgrade", "websocket"),
                ("Connection", "Upgrade"),
                ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
                ("Sec-WebSocket-Version", "13"),
            ]);
            ("GET", None)
        } else {
            ("POST", Some(b"x=1"))
        };
        let reply = http(hub.port, method, SALES, "/ws", &headers, body);
        (reply.status, code_of_or_status(&reply))
    };
    let refused = (403, "auth.origin_refused".to_owned());
    for origin in [&content_origin, &content_origin_port] {
        assert_eq!(from(origin, false), refused, "{origin}");
        assert_eq!(from(origin, true), refused, "{origin}");
    }
    let own = format!("https://{SALES}");
    assert_eq!(from(&own, false), before);

    // At the domain, the code comes back in a redirect, and the session
    // is the domain's.
    let hub_jar = hub.browser_sign_in("alice", ALICE_PASSWORD);
    let (_, landed) = sign_in_at_domain(&hub, SALES, &hub_jar);
    assert_eq!(landed.status, 404, "{}", landed.text());
    assert_eq!(code_of(&landed), "space.not_deployed");
}

/// Deploys a fixture as `space` with Alice's CLI.
fn deploy(hub: &Hub, fixture: &str, space: &str) {
    let dir = project(hub, fixture, space);
    hub.cli("alice", Some(&dir), &["init"], None).ok();
    hub.cli("alice", Some(&dir), &["deploy"], None).ok();
}

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// Opens the fixture's WebSocket on the content host at `path`, as Alice,
/// and reads the greeting.
async fn content_socket(hub: &Hub, path: &str) -> Socket {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", hub.port))
        .await
        .unwrap();
    let mut request = format!("ws://{CONTENT_HOST}:{}{path}", hub.port)
        .into_client_request()
        .unwrap();
    let token = format!("Bearer {}", hub.token("alice"));
    request
        .headers_mut()
        .insert("Authorization", token.parse().unwrap());
    let (mut socket, response) = tokio_tungstenite::client_async(request, stream)
        .await
        .expect("the WebSocket opens through the proxy");
    assert_eq!(response.status(), 101);
    let greeting = tokio::time::timeout(Duration::from_secs(30), socket.next()).await;
    assert!(matches!(greeting, Ok(Some(Ok(Message::Text(_))))));
    socket
}

/// Whether the WebSocket ends within a few seconds.
async fn ends(socket: &mut Socket) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match tokio::time::timeout_at(deadline, socket.next()).await {
            Err(_) => return false,
            Ok(None | Some(Err(_) | Ok(Message::Close(_)))) => return true,
            Ok(Some(Ok(_))) => {}
        }
    }
}

#[test]
fn in_host_mode_websockets_on_the_content_host_end_when_the_first_domain_is_attached() {
    let hub = started(Hub::with_config(|dir, port| {
        behind_proxy(
            dir,
            port,
            &format!("mode = \"host\"\nhost = \"{CONTENT_HOST}\""),
        )
    }));
    let alice = hub.token("alice");
    deploy(&hub, "per-user", "kit");
    let alias = hub.api(
        "POST",
        "/api/v1/spaces/kit/addresses",
        Some(&alice),
        Some("{\"value\":\"shop\"}"),
    );
    assert_eq!(alias.status, 201, "{}", alias.text());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (mut by_name, mut by_alias) = runtime.block_on(async {
        (
            content_socket(&hub, "/s/kit/ws").await,
            content_socket(&hub, "/shop/ws").await,
        )
    });
    // The sockets echo before the domain is attached.
    runtime.block_on(async {
        for socket in [&mut by_name, &mut by_alias] {
            socket.send(Message::text("still")).await.unwrap();
            let echoed = tokio::time::timeout(Duration::from_secs(30), socket.next()).await;
            assert!(matches!(echoed, Ok(Some(Ok(Message::Text(t)))) if t.as_str() == "still"));
        }
    });

    let added = add_domain(&hub, "kit", SALES, &alice);
    assert_eq!(added.status, 201, "{}", added.text());
    runtime.block_on(async {
        assert!(
            ends(&mut by_name).await,
            "the socket at /s/kit/ stayed open"
        );
        assert!(
            ends(&mut by_alias).await,
            "the socket at /shop/ stayed open"
        );
    });

    // The space's name is made primary again and the domain removed: the
    // content host serves the space again, and what is opened there now
    // stays open.
    let back = hub.api(
        "POST",
        "/api/v1/spaces/kit/addresses/kit/primary",
        Some(&alice),
        None,
    );
    assert_eq!(back.status, 202, "{}", back.text());
    hub.wait_for(
        "the name to be primary again",
        Duration::from_secs(120),
        || {
            addresses(&hub, "kit", &alice)
                .iter()
                .any(|a| a["value"] == "kit" && a["primary"] == true)
                .then_some(())
        },
    );
    let removed = hub.api(
        "DELETE",
        &format!("/api/v1/spaces/kit/addresses/{SALES}"),
        Some(&alice),
        None,
    );
    assert_eq!(removed.status, 204, "{}", removed.text());
    runtime.block_on(async {
        let mut again = content_socket(&hub, "/s/kit/ws").await;
        assert!(!ends(&mut again).await, "the socket at /s/kit/ was closed");
    });
}

// ------------------------------------------------------- TLS and names

/// A self-signed certificate for `names`, written as `<stem>.pem` and
/// `<stem>.key`.
fn certificate(dir: &Path, stem: &str, names: &[&str]) -> PathBuf {
    let made = rcgen::generate_simple_self_signed(
        names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>(),
    )
    .unwrap();
    let cert = dir.join(format!("{stem}.pem"));
    std::fs::write(&cert, made.cert.pem()).unwrap();
    let key = dir.join(format!("{stem}.key"));
    std::fs::write(&key, made.key_pair.serialize_pem()).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    cert
}

/// Connects over TLS, asking for `server_name` and trusting only the
/// certificate in `trust`.
fn tls(
    port: u16,
    server_name: &str,
    trust: &Path,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>, String> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(trust).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = ServerName::try_from(server_name.to_owned()).unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut stream = rustls::StreamOwned::new(conn, tcp);
    // The handshake, now, so that its failure is the answer.
    while stream.conn.is_handshaking() {
        stream
            .conn
            .complete_io(&mut stream.sock)
            .map_err(|e| e.to_string())?;
    }
    Ok(stream)
}

/// One request over TLS, on a connection to `port` for `server_name` that
/// trusts `trust`. `host` is the `Host` header.
fn tls_request(
    (port, server_name, trust): (u16, &str, &Path),
    host: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Reply {
    let mut stream = tls(port, server_name, trust).expect("a TLS connection");
    exchange(
        &mut stream,
        method,
        host,
        path,
        headers,
        body.map(str::as_bytes),
    )
}

struct TlsHub {
    hub: Hub,
    certs: PathBuf,
}

impl TlsHub {
    fn hub_cert(&self) -> PathBuf {
        self.certs.join("hub.pem")
    }

    fn cli(&self, profile: &str, args: &[&str], stdin: Option<&str>) -> Ran {
        self.cli_in(profile, None, args, stdin)
    }

    fn cli_in(&self, profile: &str, cwd: Option<&Path>, args: &[&str], stdin: Option<&str>) -> Ran {
        let mut command = cli_command(&self.hub.dir.path().join("cli").join(profile), args);
        command
            .env("SSL_CERT_FILE", self.hub_cert())
            .env_remove("SSL_CERT_DIR");
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        run(command, stdin)
    }

    /// Starts a Hub that ends TLS itself with `hub.pem` of `certs`, with
    /// this `[content]` table, and signs the administrator in with the
    /// CLI.
    fn start(certs: &Path, content: &str) -> TlsHub {
        let mut hub = Hub::with_config(|root, port| {
            let certs = certs.display();
            let root = root.display();
            format!(
                "[server]\nhub_host = \"{HUB_HOST}\"\nlisten = \"127.0.0.1:{port}\"\n\
                 data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
                 tls_cert = \"{certs}/hub.pem\"\ntls_key = \"{certs}/hub.key\"\n\n\
                 [content]\n{content}\n\n{}",
                tail()
            )
        });
        let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
        let hub_cert = certs.join("hub.pem");
        hub.start_until(|hub| {
            tls(hub.port, HUB_HOST, &hub_cert).is_ok_and(|mut stream| {
                exchange(&mut stream, "GET", HUB_HOST, "/api/v1/meta", &[], None).status == 200
            })
        });
        let started = TlsHub {
            hub,
            certs: certs.to_owned(),
        };
        let server = format!("https://{HUB_HOST}:{}", started.hub.port);
        started
            .cli(
                "admin",
                &[
                    "login",
                    "--server",
                    &server,
                    "--username",
                    "admin",
                    "--password-stdin",
                    "--admin",
                ],
                Some(&format!("{otp}\n{ADMIN_PASSWORD}\n")),
            )
            .ok();
        started
    }

    /// A request over TLS for `name`, with `name` and the port as `Host`,
    /// trusting only `trust`.
    fn at(&self, name: &str, trust: &Path, path: &str, headers: &[(&str, &str)]) -> Reply {
        tls_request(
            (self.hub.port, name, trust),
            &format!("{name}:{}", self.hub.port),
            "GET",
            path,
            headers,
            None,
        )
    }

    fn api(&self, method: &str, path: &str, token: &str, json: Option<&str>) -> Reply {
        let bearer = format!("Bearer {token}");
        let mut headers = vec![("Authorization", bearer.as_str())];
        if json.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        tls_request(
            (self.hub.port, HUB_HOST, &self.hub_cert()),
            &format!("{HUB_HOST}:{}", self.hub.port),
            method,
            path,
            &headers,
            json,
        )
    }
}

#[test]
fn over_tls_the_certificate_is_chosen_by_server_name_and_host_must_match_it() {
    let certs = tempfile::tempdir().unwrap();
    let dir = certs.path();
    certificate(dir, "hub", &[HUB_HOST]);
    certificate(dir, "wild", &["*.apps.example.org"]);
    certificate(dir, "exact", &["shop.apps.example.org"]);
    let mut hub = Hub::with_config(|root, port| {
        let certs = dir.display();
        let root = root.display();
        format!(
            "[server]\nhub_host = \"{HUB_HOST}\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
             tls_cert = \"{certs}/hub.pem\"\ntls_key = \"{certs}/hub.key\"\n\n\
             [content]\nmode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\n\
             custom_domains = [\"{SUFFIX}\", \"other.example.org\"]\n\
             certificates = [\n\
               {{ cert = \"{certs}/wild.pem\", key = \"{certs}/wild.key\" }},\n\
               {{ cert = \"{certs}/exact.pem\", key = \"{certs}/exact.key\" }},\n\
               {{ cert = \"{certs}/missing.pem\", key = \"{certs}/missing.key\" }},\n\
             ]\n\n{}",
            tail()
        )
    });
    let tls_hub = TlsHub {
        certs: dir.to_owned(),
        hub: {
            let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
            let hub_cert = dir.join("hub.pem");
            hub.start_until(|hub| {
                tls(hub.port, HUB_HOST, &hub_cert).is_ok_and(|mut stream| {
                    exchange(&mut stream, "GET", HUB_HOST, "/api/v1/meta", &[], None).status == 200
                })
            });
            std::fs::write(hub.dir.path().join("otp"), otp).unwrap();
            hub
        },
    };
    let hub = &tls_hub.hub;
    // A listed certificate that is missing is reported; the Hub started.
    assert!(
        hub.log().contains("missing.pem") && hub.log().contains("is not used"),
        "{}",
        hub.log()
    );
    let check = hub.operator(&["check"]);
    assert!(check.stdout.contains("missing.pem"), "{}", check.all());
    assert!(
        check
            .stdout
            .contains("certificates for *.apps.example.org, shop.apps.example.org"),
        "{}",
        check.all()
    );

    let otp = std::fs::read_to_string(hub.dir.path().join("otp")).unwrap();
    let server = format!("https://{HUB_HOST}:{}", hub.port);
    tls_hub
        .cli(
            "admin",
            &[
                "login",
                "--server",
                &server,
                "--username",
                "admin",
                "--password-stdin",
                "--admin",
            ],
            Some(&format!("{otp}\n{ADMIN_PASSWORD}\n")),
        )
        .ok();
    let token = hub.token("admin");
    let made = tls_hub.api(
        "POST",
        "/api/v1/spaces",
        &token,
        Some(&format!("{{\"name\":\"{SPACE}\",\"type\":\"fastapi\"}}")),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let add = |value: &str| {
        tls_hub.api(
            "POST",
            &format!("/api/v1/spaces/{SPACE}/addresses"),
            &token,
            Some(&format!("{{\"value\":\"{value}\",\"kind\":\"domain\"}}")),
        )
    };
    for value in [SALES, "shop.apps.example.org"] {
        let added = add(value);
        assert_eq!(added.status, 201, "{}", added.text());
        assert_eq!(added.json()["certificate"], true);
        assert!(
            added.json()["url"]
                .as_str()
                .unwrap()
                .starts_with(&format!("https://{value}:")),
            "{}",
            added.text()
        );
    }
    // A name no listed certificate covers is attached, and shown so.
    let bare = add("x.other.example.org");
    assert_eq!(bare.status, 201, "{}", bare.text());
    assert_eq!(bare.json()["certificate"], false);
    let listed = tls_hub
        .cli("admin", &["addresses", "list", SPACE], None)
        .ok();
    assert!(listed.stdout.contains("no certificate"), "{}", listed.all());
    let fourth = add("d.apps.example.org");
    assert_eq!(fourth.status, 409);
    assert_eq!(code_of(&fourth), "conflict.address_limit");

    let port = hub.port;
    let wild = dir.join("wild.pem");
    let exact = dir.join("exact.pem");
    let page = |name: &str, trust: &Path, host: &str| {
        tls_request(
            (port, name, trust),
            host,
            "GET",
            "/",
            &[("Accept", "text/html")],
            None,
        )
    };

    // The wildcard certificate serves the domain; the flow begins there,
    // with a `__Host-` cookie.
    let begun = page(SALES, &wild, &format!("{SALES}:{port}"));
    assert_eq!(begun.status, 302, "{}", begun.text());
    assert!(
        begun
            .header("location")
            .unwrap()
            .starts_with(&format!("https://{HUB_HOST}:{port}/auth/authorize?"))
    );
    let state = set_cookie(&begun, "__Host-openseat_state").expect("a state cookie");
    assert!(state.contains("Secure"), "{state}");

    // An exact name comes before a wildcard: `shop` is served with its own
    // certificate, which a client that trusts only the wildcard refuses.
    assert_eq!(
        page("shop.apps.example.org", &exact, "shop.apps.example.org").status,
        302
    );
    let refused = tls(port, "shop.apps.example.org", &wild).err().unwrap();
    assert!(refused.contains("certificate"), "{refused}");

    // A name without a certificate gets none: the handshake fails.
    // The server ends the handshake with an alert of its own; a client
    // that was sent a certificate it does not trust would fail by itself.
    for trust in [&wild, &exact, &dir.join("hub.pem")] {
        let none = tls(port, "x.other.example.org", trust).err().unwrap();
        assert!(none.contains("received fatal alert"), "{none}");
    }

    // `Host` must be the name of the handshake: another space's domain,
    // the Hub, or a content host on the same connection is refused.
    for host in [
        "shop.apps.example.org".to_owned(),
        format!("{HUB_HOST}:{port}"),
        format!("{SPACE}.{CONTENT_DOMAIN}:{port}"),
    ] {
        let reply = page(SALES, &wild, &host);
        assert_eq!(reply.status, 421, "{host}: {}", reply.text());
    }
    // A covered name that is no space's address reaches no space.
    let unknown = page(
        "unknown.apps.example.org",
        &wild,
        "unknown.apps.example.org",
    );
    assert_eq!(unknown.status, 421, "{}", unknown.text());
    // A removed domain is no longer served.
    let removed = tls_hub.api(
        "DELETE",
        &format!("/api/v1/spaces/{SPACE}/addresses/{SALES}"),
        &token,
        None,
    );
    assert_eq!(removed.status, 204, "{}", removed.text());
    assert_eq!(page(SALES, &wild, SALES).status, 421);
    // The Hub host is served as before.
    let meta = tls_request(
        (port, HUB_HOST, &dir.join("hub.pem")),
        HUB_HOST,
        "GET",
        "/api/v1/meta",
        &[],
        None,
    );
    assert_eq!(meta.status, 200, "{}", meta.text());
}

#[test]
fn with_domains_on_one_certificate_for_the_hub_and_its_content_still_serves_spaces() {
    // The operator's one certificate covers the Hub and every name under
    // the content domain; there is no `content.tls_cert`.
    let certs = tempfile::tempdir().unwrap();
    let dir = certs.path();
    let wildcard = format!("*.{CONTENT_DOMAIN}");
    let hub_cert = certificate(dir, "hub", &[HUB_HOST, &wildcard]);
    let mut hub = Hub::with_config(|root, port| {
        let certs = dir.display();
        let root = root.display();
        format!(
            "[server]\nhub_host = \"{HUB_HOST}\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
             tls_cert = \"{certs}/hub.pem\"\ntls_key = \"{certs}/hub.key\"\n\n\
             [content]\nmode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\n\
             custom_domains = [\"{SUFFIX}\"]\n\n{}",
            tail()
        )
    });
    hub.operator(&["init-admin"]).ok();
    hub.start_until(|hub| {
        tls(hub.port, HUB_HOST, &hub_cert).is_ok_and(|mut stream| {
            exchange(&mut stream, "GET", HUB_HOST, "/api/v1/meta", &[], None).status == 200
        })
    });
    // A space's name under the content domain completes the handshake
    // with that certificate and reaches the proxy: no such space.
    let name = format!("{SPACE}.{CONTENT_DOMAIN}");
    let reply = tls_request(
        (hub.port, &name, &hub_cert),
        &format!("{name}:{}", hub.port),
        "GET",
        "/",
        &[],
        None,
    );
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert_eq!(code_of(&reply), "request.not_found");
    // A name that is neither the Hub's, content, nor covered by a listed
    // certificate still gets none.
    let none = tls(hub.port, SALES, &hub_cert).err().unwrap();
    assert!(none.contains("received fatal alert"), "{none}");
}

#[test]
fn a_deployed_space_is_served_at_its_domain_with_the_listed_certificate() {
    let certs = tempfile::tempdir().unwrap();
    let dir = certs.path();
    certificate(dir, "hub", &[HUB_HOST]);
    let listed = certificate(dir, "sales", &[SALES]);
    let tls_hub = TlsHub::start(
        dir,
        &format!(
            "mode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\n\
             custom_domains = [\"{SUFFIX}\"]\n\
             certificates = [{{ cert = \"{d}/sales.pem\", key = \"{d}/sales.key\" }}]",
            d = dir.display()
        ),
    );
    let hub = &tls_hub.hub;
    let project = project(hub, "fastapi", SPACE);
    tls_hub
        .cli_in("admin", Some(&project), &["init"], None)
        .ok();
    tls_hub
        .cli_in("admin", Some(&project), &["deploy"], None)
        .ok();
    let token = hub.token("admin");
    let added = tls_hub.api(
        "POST",
        &format!("/api/v1/spaces/{SPACE}/addresses"),
        &token,
        Some(&format!("{{\"value\":\"{SALES}\",\"kind\":\"domain\"}}")),
    );
    assert_eq!(added.status, 201, "{}", added.text());
    assert_eq!(added.json()["certificate"], true);

    // The connection for the domain presents the listed certificate, and
    // the fixture answers at the root.
    let mut stream = tls(hub.port, SALES, &listed).expect("a TLS connection");
    let presented = stream.conn.peer_certificates().unwrap()[0].clone();
    let expected = CertificateDer::pem_file_iter(&listed)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(presented, expected);
    let bearer = format!("Bearer {token}");
    let page = exchange(
        &mut stream,
        "GET",
        &format!("{SALES}:{}", hub.port),
        "/",
        &[("Authorization", &bearer)],
        None,
    );
    assert_eq!(page.status, 200, "{}", page.text());
    assert_eq!(page.json()["fixture"], "fastapi");
}

#[test]
fn in_host_mode_a_domain_without_a_certificate_still_takes_the_space_off_the_content_host() {
    let certs = tempfile::tempdir().unwrap();
    let dir = certs.path();
    // One certificate for the Hub and the content host; none for the
    // domain.
    let hub_cert = certificate(dir, "hub", &[HUB_HOST, CONTENT_HOST]);
    let tls_hub = TlsHub::start(
        dir,
        &format!("mode = \"host\"\nhost = \"{CONTENT_HOST}\"\ncustom_domains = \"admin\""),
    );
    let token = tls_hub.hub.token("admin");
    let made = tls_hub.api(
        "POST",
        "/api/v1/spaces",
        &token,
        Some(&format!("{{\"name\":\"{SPACE}\",\"type\":\"fastapi\"}}")),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let alias = tls_hub.api(
        "POST",
        &format!("/api/v1/spaces/{SPACE}/addresses"),
        &token,
        Some("{\"value\":\"shop\"}"),
    );
    assert_eq!(alias.status, 201, "{}", alias.text());
    let bearer = format!("Bearer {token}");
    let at = |path: &str| {
        let reply = tls_hub.at(CONTENT_HOST, &hub_cert, path, &[("Authorization", &bearer)]);
        (reply.status, code_of_or_status(&reply))
    };
    let paths = [
        format!("/s/{SPACE}/"),
        format!("/s/{SPACE}/x"),
        "/shop/".to_owned(),
        "/shop/x".to_owned(),
    ];
    for path in &paths {
        assert_eq!(at(path), (404, "space.not_deployed".to_owned()), "{path}");
    }

    // The content host itself cannot be attached.
    let add = |value: &str| {
        tls_hub.api(
            "POST",
            &format!("/api/v1/spaces/{SPACE}/addresses"),
            &token,
            Some(&format!("{{\"value\":\"{value}\",\"kind\":\"domain\"}}")),
        )
    };
    let refused = add(CONTENT_HOST);
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert_eq!(code_of(&refused), "address.invalid_domain");
    assert!(
        refused.text().contains("content host"),
        "{}",
        refused.text()
    );

    // A domain that no certificate covers is attached, and cannot be
    // served: the handshake for it fails.
    let added = add(SALES);
    assert_eq!(added.status, 201, "{}", added.text());
    assert_eq!(added.json()["certificate"], false);
    let none = tls(tls_hub.hub.port, SALES, &hub_cert).err().unwrap();
    assert!(none.contains("received fatal alert"), "{none}");
    // All the same, the content host no longer serves the space.
    for path in &paths {
        assert_eq!(at(path), (404, "request.not_found".to_owned()), "{path}");
    }
}

// --------------------------------------------------------------- check

#[test]
fn check_warns_when_a_listed_suffix_is_also_the_suffix_of_the_hub_host() {
    let hub = Hub::with_config(|dir, port| {
        let root = dir.display();
        format!(
            "[server]\nhub_host = \"hub.example.org\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
             allow_insecure_cookies = true\ntrusted_proxies = [\"127.0.0.1\"]\n\n\
             [content]\nmode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\n\
             custom_domains = [\"example.org\"]\ntls_terminated_upstream = true\n\n{}",
            // `allow_unprotected` needs a loopback `hub_host`; this one
            // is not, and names no credential.
            tail().replace(SAFEGUARDS, "")
        )
    });
    let check = hub.operator(&["check"]);
    assert!(
        check
            .all()
            .contains("which is also the suffix of server.hub_host `hub.example.org`"),
        "{}",
        check.all()
    );
    // A suffix used for nothing else draws no such warning.
    let quiet = Hub::with_config(|dir, port| {
        behind_proxy(
            dir,
            port,
            &format!("mode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\""),
        )
    });
    let check = quiet.operator(&["check"]);
    assert!(!check.all().contains("also the suffix"), "{}", check.all());
    assert!(
        check.all().contains("every attached domain is served"),
        "{}",
        check.all()
    );
}

/// B12 holds at every use, not only when attaching: in `host` mode an
/// integration for viewers needs a custom domain when it is attached, on
/// the connect page, and once the last domain is removed the CLI says the
/// viewers' tokens stop.
#[test]
fn in_host_mode_an_integration_for_viewers_needs_a_custom_domain_whenever_it_is_used() {
    // The hosts of the template are listed so that making the integration
    // does not depend on what this machine's resolver answers for them:
    // nothing here calls them.
    let hub = started(Hub::with_config(|dir, port| {
        behind_proxy(
            dir,
            port,
            &format!("mode = \"host\"\nhost = \"{CONTENT_HOST}\""),
        ) + "\n[integrations]\nallow_private_hosts = [\"api.github.com\", \"github.com\"]\n"
    }));
    let admin = hub.token("admin");
    let made = hub.api(
        "POST",
        "/api/v1/integrations",
        Some(&admin),
        Some(
            r#"{"name":"gh","template":"github","kind":"user","client_id":"gh-client","client_secret":"a secret of the test","scopes":["repo"]}"#,
        ),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let alice = hub.token("alice");
    let attach = || {
        hub.api(
            "PUT",
            &format!("/api/v1/spaces/{SPACE}/integrations/gh"),
            Some(&alice),
            Some(r#"{"as":"viewer"}"#),
        )
    };
    let refused = attach();
    assert_eq!(
        (refused.status, code_of(&refused).as_str()),
        (409, "integration.attach_refused"),
        "{}",
        refused.text()
    );
    assert_eq!(add_domain(&hub, SPACE, SALES, &alice).status, 201);
    let attached = attach();
    assert_eq!(attached.status, 200, "{}", attached.text());
    let space_id = hub
        .api(
            "GET",
            &format!("/api/v1/spaces/{SPACE}"),
            Some(&alice),
            None,
        )
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let jar = hub.browser_sign_in("alice", ALICE_PASSWORD);
    let cookie = jar.header();
    let connect_page = || {
        http(
            hub.port,
            "GET",
            &hub.hub_host(),
            &format!("/auth/connect?space={space_id}&integration=gh&return=%2F"),
            &[("Cookie", cookie.as_str())],
            None,
        )
    };
    let shown = connect_page();
    assert_eq!(shown.status, 200, "{}", shown.text());

    // The last domain goes: the CLI says so, and the connect page refuses.
    hub.cli(
        "alice",
        None,
        &["addresses", "set-primary", SPACE, SPACE],
        None,
    )
    .ok();
    let removed = hub
        .cli("alice", None, &["addresses", "remove", SPACE, SALES], None)
        .ok();
    assert!(
        removed.stderr.contains("no custom domain left"),
        "{}",
        removed.all()
    );
    let json = hub.cli(
        "alice",
        None,
        &["--json", "addresses", "remove", SPACE, SALES],
        None,
    );
    assert_ne!(json.code, 0, "removed twice: {}", json.all());
    let refused = connect_page();
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert!(
        refused.text().contains("custom domain"),
        "{}",
        refused.text()
    );
}
