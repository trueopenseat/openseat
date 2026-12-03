//! Aliases for real (acceptance gate G-7, in `subdomain` mode; the `host`
//! half is in `e2e_host_mode.rs`): the `openseat-hub` binary with the
//! testing-only `process` backend and the `openseat` CLI.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.

mod common;

use common::{ADMIN_PASSWORD, Hub, Jar, Reply, project};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const ALICE_PASSWORD: &str = "alice has a long password";
const KIT: &str = "kit";
const OTHER: &str = "other";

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

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// Opens the fixture's WebSocket at an address of a space, as `user`, and
/// reads the greeting.
async fn socket(hub: &Hub, address: &str, user: &str) -> Socket {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", hub.port))
        .await
        .unwrap();
    let mut request = format!("ws://{}/ws", hub.space_host(address))
        .into_client_request()
        .unwrap();
    let token = format!("Bearer {}", hub.token(user));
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

fn deploy(hub: &Hub, fixture: &str, space: &str) {
    let dir = project(hub, fixture, space);
    hub.cli("alice", Some(&dir), &["init"], None).ok();
    hub.cli("alice", Some(&dir), &["deploy"], None).ok();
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

fn add(hub: &Hub, space: &str, alias: &str, token: &str) -> Reply {
    hub.api(
        "POST",
        &format!("/api/v1/spaces/{space}/addresses"),
        Some(token),
        Some(&format!("{{\"value\":\"{alias}\"}}")),
    )
}

fn code_of(reply: &Reply) -> String {
    reply.json()["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no error code in {}", reply.text()))
        .to_owned()
}

#[test]
fn an_alias_serves_its_space_and_follows_the_rules_for_addresses() {
    let mut hub = Hub::new();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    add_user(&hub, "alice", "publisher", ALICE_PASSWORD);
    add_user(&hub, "bob", "viewer", "bob has a long password too");
    let alice = hub.token("alice");
    let bearer = format!("Bearer {alice}");
    let auth = [("Authorization", bearer.as_str())];
    let url_of = |name: &str| format!("http://{}/", hub.space_host(name));

    deploy(&hub, "per-user", KIT);
    deploy(&hub, "fastapi", OTHER);
    let at_name = hub.space(KIT, "GET", "/", &auth);
    assert_eq!(at_name.status, 200, "{}", at_name.text());
    assert_eq!(at_name.json()["url"], url_of(KIT).as_str());
    let first_instance = at_name.json()["instance"].as_str().unwrap().to_owned();
    // Before it is an alias, the name is nobody's.
    assert_eq!(hub.space("shop", "GET", "/", &auth).status, 404);

    // --- an alias serves the space, from the moment it is added ---
    let added = hub
        .cli("alice", None, &["addresses", "add", KIT, "shop"], None)
        .ok();
    assert!(added.stdout.contains(&url_of("shop")), "{}", added.all());
    let at_alias = hub.space("shop", "GET", "/", &auth);
    assert_eq!(at_alias.status, 200, "{}", at_alias.text());
    assert_eq!(at_alias.json()["fixture"], "per-user");
    assert_eq!(at_alias.json()["instance"], first_instance.as_str());
    // The application is still told its primary address.
    assert_eq!(at_alias.json()["url"], url_of(KIT).as_str());
    let listed = addresses(&hub, KIT, &alice);
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!(listed[0]["value"], KIT);
    assert_eq!(listed[0]["kind"], "generated");
    assert_eq!(listed[0]["primary"], true);
    assert_eq!(listed[1]["value"], "shop");
    assert_eq!(listed[1]["kind"], "alias");
    assert_eq!(listed[1]["primary"], false);
    assert_eq!(listed[1]["url"], url_of("shop").as_str());
    // Addresses are the owner's to see and change.
    let bob = hub.token("bob");
    let peek = hub.api(
        "GET",
        &format!("/api/v1/spaces/{KIT}/addresses"),
        Some(&bob),
        None,
    );
    assert!(matches!(peek.status, 403 | 404), "{}", peek.status);
    assert!(matches!(add(&hub, KIT, "bobs", &bob).status, 403 | 404));
    assert_eq!(hub.space("bobs", "GET", "/", &auth).status, 404);

    // --- an alias equal to another space's name, or reserved, is refused ---
    for taken in [OTHER, KIT, "shop", "www", "api", "admin", "hub"] {
        let refused = add(&hub, OTHER, taken, &alice);
        assert_eq!(refused.status, 409, "{taken}: {}", refused.text());
        assert_eq!(code_of(&refused), "conflict.address_taken", "{taken}");
    }
    // What is not a name by the rule for space names is no address.
    for bad in [
        "Shop",
        "a.b",
        "..",
        "a/b",
        "-x",
        "",
        "xn--80ak6aa92e",
        "ab--c",
    ] {
        let refused = add(&hub, OTHER, bad, &alice);
        assert_eq!(refused.status, 400, "{bad:?}: {}", refused.text());
    }
    // Nor is a new space given a name in the encoded form.
    let made = hub.api(
        "POST",
        "/api/v1/spaces",
        Some(&alice),
        Some("{\"name\":\"xn--80ak6aa92e\",\"type\":\"fastapi\"}"),
    );
    assert_eq!(made.status, 400, "{}", made.text());
    // And a space cannot be created under a name that is an alias.
    let made = hub.api(
        "POST",
        "/api/v1/spaces",
        Some(&alice),
        Some("{\"name\":\"shop\",\"type\":\"fastapi\"}"),
    );
    assert_eq!(made.status, 409, "{}", made.text());

    // --- two requests for one alias at once leave it with one space ---
    let answers: Vec<u16> = std::thread::scope(|scope| {
        let asks: Vec<_> = [KIT, OTHER]
            .into_iter()
            .map(|space| {
                let (hub, alice) = (&hub, &alice);
                scope.spawn(move || add(hub, space, "race", alice).status)
            })
            .collect();
        asks.into_iter().map(|a| a.join().unwrap()).collect()
    });
    let mut sorted = answers.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, [201, 409], "{answers:?}");
    let holders: Vec<&str> = [KIT, OTHER]
        .into_iter()
        .filter(|space| {
            addresses(&hub, space, &alice)
                .iter()
                .any(|a| a["value"] == "race")
        })
        .collect();
    assert_eq!(holders.len(), 1, "{holders:?}");
    let served = hub.space("race", "GET", "/", &auth).json();
    let expected = if holders[0] == KIT {
        "per-user"
    } else {
        "fastapi"
    };
    assert_eq!(served["fixture"], expected);

    // --- a sixth alias is refused ---
    let have = addresses(&hub, OTHER, &alice).len() - 1;
    for n in have..5 {
        let reply = add(&hub, OTHER, &format!("more-{n}"), &alice);
        assert_eq!(reply.status, 201, "{}", reply.text());
    }
    let sixth = hub.cli("alice", None, &["addresses", "add", OTHER, "sixth"], None);
    assert_ne!(sixth.code, 0);
    assert!(
        sixth.all().contains("conflict.address_limit"),
        "{}",
        sixth.all()
    );
    assert_eq!(hub.space("sixth", "GET", "/", &auth).status, 404);

    // --- set-primary changes OPENSEAT_URL in a new instance ---
    let changed = hub
        .cli(
            "alice",
            None,
            &["addresses", "set-primary", KIT, "shop"],
            None,
        )
        .ok();
    assert!(
        changed.stdout.contains("primary address"),
        "{}",
        changed.all()
    );
    let now = hub.space("shop", "GET", "/", &auth).json();
    assert_eq!(now["url"], url_of("shop").as_str());
    assert_ne!(now["instance"], first_instance.as_str());
    // The address made from the name serves on, by the same instance.
    let by_name = hub.space(KIT, "GET", "/", &auth).json();
    assert_eq!(by_name["instance"], now["instance"]);
    let status = hub
        .cli("alice", None, &["--json", "status", "--space", KIT], None)
        .ok();
    assert!(status.stdout.contains(&url_of("shop")), "{}", status.stdout);
    // The primary address cannot be taken away from under the instances,
    // and the address made from the name never.
    for value in ["shop", KIT] {
        let refused = hub.cli("alice", None, &["addresses", "remove", KIT, value], None);
        assert_ne!(refused.code, 0, "{value}");
        assert!(
            refused.all().contains("request.invalid"),
            "{}",
            refused.all()
        );
    }
    assert_eq!(hub.space("shop", "GET", "/", &auth).status, 200);

    // --- and can return to the generated address ---
    hub.cli("alice", None, &["addresses", "set-primary", KIT, KIT], None)
        .ok();
    let back = hub.space(KIT, "GET", "/", &auth).json();
    assert_eq!(back["url"], url_of(KIT).as_str());
    assert_ne!(back["instance"], now["instance"]);

    // --- in subdomain mode a content session is for one address ---
    let hub_jar = hub.browser_sign_in("alice", ALICE_PASSWORD);
    let mut at_kit = Jar::default();
    let page = hub.open_at(&hub.space_host(KIT), "/", &hub_jar, &mut at_kit);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(at_kit.has("openseat_content"));
    let cookie = at_kit.header();
    let html = [("Accept", "text/html"), ("Cookie", cookie.as_str())];
    assert_eq!(hub.space(KIT, "GET", "/", &html).status, 200);
    // Presented at the alias, the same cookie opens nothing. A browser
    // would not send it there; a request that does counts as one without
    // a session and is sent to sign in, and the application never sees
    // it.
    let to_sign_in = |reply: &Reply| {
        assert_eq!(reply.status, 302, "{}", reply.text());
        assert!(
            reply
                .header("location")
                .unwrap()
                .starts_with(&format!("{}/auth/authorize?", hub.hub_origin())),
            "{:?}",
            reply.header("location")
        );
        assert!(!reply.text().contains("\"fixture\""));
    };
    let elsewhere = hub.space("shop", "GET", "/", &html);
    to_sign_in(&elsewhere);
    // The flow that began at the alias returns to the alias.
    let mut at_shop = Jar::default();
    let page = hub.open_at(&hub.space_host("shop"), "/?x=1", &hub_jar, &mut at_shop);
    assert_eq!(page.status, 200, "{}", page.text());
    assert_ne!(at_shop.header(), at_kit.header());
    let shop_cookie = at_shop.header();
    let crossed = hub.space(
        KIT,
        "GET",
        "/",
        &[("Accept", "text/html"), ("Cookie", shop_cookie.as_str())],
    );
    to_sign_in(&crossed);

    // --- remove stops serving the alias at once, and what is open
    //     through it closes; what is open through another address of
    //     the space stays ---
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut through_shop = runtime.block_on(socket(&hub, "shop", "alice"));
    let mut through_kit = runtime.block_on(socket(&hub, KIT, "alice"));
    hub.cli("alice", None, &["addresses", "remove", KIT, "shop"], None)
        .ok();
    assert_eq!(hub.space("shop", "GET", "/", &auth).status, 404);
    runtime.block_on(async {
        let ended = async {
            loop {
                match through_shop.next().await {
                    None | Some(Err(_) | Ok(Message::Close(_))) => return,
                    Some(Ok(_)) => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), ended)
            .await
            .expect("the WebSocket through the removed alias closes");
        through_kit
            .send(Message::Text("still here".into()))
            .await
            .unwrap();
        let echoed = async {
            loop {
                match through_kit.next().await {
                    Some(Ok(Message::Text(text))) => return text.as_str() == "still here",
                    Some(Ok(_)) => {}
                    _ => return false,
                }
            }
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(10), echoed)
                .await
                .unwrap_or(false),
            "the WebSocket through the space's own address stayed open"
        );
    });
    let with_session = hub.space(
        "shop",
        "GET",
        "/",
        &[("Accept", "text/html"), ("Cookie", shop_cookie.as_str())],
    );
    assert_eq!(with_session.status, 404, "{}", with_session.text());
    assert_eq!(hub.space(KIT, "GET", "/", &auth).status, 200);
    // The name is free again, for any space.
    let reply = add(&hub, KIT, "shop", &alice);
    assert_eq!(reply.status, 201, "{}", reply.text());

    // --- a deleted space takes its addresses with it ---
    hub.cli("alice", None, &["delete", "--space", KIT, "--yes"], None)
        .ok();
    hub.wait_for("the alias to stop serving", Duration::from_secs(20), || {
        (hub.space("shop", "GET", "/", &auth).status == 404).then_some(())
    });
    assert_eq!(hub.space(KIT, "GET", "/", &auth).status, 404);
}
