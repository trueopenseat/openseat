//! The Hub socket (acceptance gates G-4 to G-7 and the 2b.3 part of G-8),
//! against a real `openseat-hub` process with the `process` backend, the
//! real CLI, the stand-ins of `common/standin.rs`, and two fixtures that
//! speak the socket with Python's standard library: `hub-socket` (a
//! FastAPI application, the `viewer-token` and `self-status` fixture) and
//! `hub-socket-job` (a script, the `owner-token` fixture).
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.
//!
//! Part of the neutral suite: with `OPENSEAT_TEST_BACKEND=systemd` it runs
//! on the systemd backend (`scripts/host-tests.sh neutral`), and the parts
//! that name the `process` backend say that they are skipped.

mod common;
#[path = "common/standin.rs"]
mod standin;
#[path = "common/world.rs"]
mod world;

use common::{Jar, Reply, http, project};
use standin::{Account, TOKEN_PREFIX, tokens_in};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use world::*;

/// One request on a Hub socket, as an application makes it, no faster
/// than the socket's allowance refills (10 a second). On a fast machine
/// the requests of a test, one straight after another, otherwise use up
/// the allowance of 20 within a second of a Hub's start and the next is
/// refused with 429: the Hub's log of such a refusal showed 22 requests
/// admitted in the 0.3 seconds after the restart.
fn on_socket(socket: &Path, method: &str, path: &str, body: &[u8]) -> (u16, serde_json::Value) {
    std::thread::sleep(Duration::from_millis(110));
    on_socket_at_once(socket, method, path, body)
}

/// One request on a Hub socket with no pause before it.
fn on_socket_at_once(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
) -> (u16, serde_json::Value) {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: hub\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    let text = String::from_utf8_lossy(&answer).into_owned();
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    (status, serde_json::from_str(body).unwrap_or_default())
}

/// Checks a Hub socket's answer: its status and, where given, its error
/// code. On a failure the Hub's log is shown, which says why a socket
/// refused a request for its rate.
#[track_caller]
fn expect(w: &World, answer: &(u16, serde_json::Value), status: u16, code: Option<&str>) {
    let (got, body) = answer;
    let got_code = body["code"].as_str();
    let code_differs = code.is_some_and(|code| got_code != Some(code));
    assert!(
        *got == status && !code_differs,
        "the Hub socket answered {got} {body}, not {status} {code:?}\nHub log:\n{}",
        w.hub.log()
    );
}

fn token_body(identity: Option<&str>) -> Vec<u8> {
    match identity {
        Some(identity) => serde_json::json!({ "identity": identity })
            .to_string()
            .into_bytes(),
        None => b"{}".to_vec(),
    }
}

/// A space of the `hub-socket` fixture, deployed by `owner`.
fn deploy_fixture(w: &World, fixture: &str, owner: &str, space: &str) -> PathBuf {
    let dir = project(&w.hub, fixture, space);
    w.hub.cli(owner, Some(&dir), &["init"], None).ok();
    let deployed = w.hub.cli(owner, Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    dir
}

/// What the fixture answered a viewer with the space's cookies.
fn fixture(w: &World, space: &str, jar: &Jar, path: &str) -> serde_json::Value {
    let cookie = jar.header();
    let reply = http(
        w.hub.port,
        "GET",
        &w.hub.space_host(space),
        path,
        &[("Cookie", cookie.as_str())],
        None,
    );
    w.seen.keep(&reply);
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()
}

fn code_of(answer: &serde_json::Value) -> String {
    answer["body"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// A page of the Hub host as a browser asks for it; a form is posted
/// with `form` as its body.
fn page(w: &World, method: &str, path: &str, jar: &Jar, form: Option<&str>) -> Reply {
    let cookie = jar.header();
    let origin = w.hub.hub_origin();
    let mut headers = vec![("Cookie", cookie.as_str())];
    if method == "POST" {
        headers.push(("Origin", origin.as_str()));
        headers.push(("Content-Type", "application/x-www-form-urlencoded"));
    }
    let reply = http(
        w.hub.port,
        method,
        &w.hub.hub_host(),
        path,
        &headers,
        (method == "POST").then(|| form.unwrap_or("").as_bytes()),
    );
    w.seen.keep(&reply);
    reply
}

fn local(w: &World, url: &str) -> String {
    url.strip_prefix(&w.hub.hub_origin())
        .unwrap_or_else(|| panic!("not on the Hub host: {url}"))
        .to_owned()
}

/// The value of an attribute after `marker` in a page.
fn attribute(html: &str, marker: &str, name: &str) -> String {
    let rest = &html[html
        .find(marker)
        .unwrap_or_else(|| panic!("{marker} in {html}"))..];
    let rest = &rest[rest.find(&format!("{name}=\"")).unwrap() + name.len() + 2..];
    rest[..rest.find('"').unwrap()].replace("&amp;", "&")
}

/// Follows the `url` of a refusal through connecting to the consent
/// page, as the viewer's browser does. Returns the consent page.
fn connect_then_consent(w: &World, jar: &mut Jar, url: &str) -> Reply {
    let first = page(w, "GET", &local(w, url), jar, None);
    assert_eq!(first.status, 200, "{}", first.text());
    let html = first.text();
    if html.contains("name=\"decision\"") {
        return first;
    }
    // No connection yet: the Connect button starts the flow, which comes
    // back to this page.
    let action = attribute(&html, "<form method=\"post\"", "action");
    assert!(action.contains("next="), "{action}");
    let started = page(w, "POST", &action, jar, None);
    assert_eq!(started.status, 303, "{}", started.text());
    jar.take(&started);
    let back = w.si.authorize(started.header("location").unwrap());
    let confirm = page(w, "GET", &local(w, &back), jar, None);
    jar.take(&confirm);
    let action = attribute(&confirm.text(), "<form method=\"post\"", "action");
    let done = page(w, "POST", &action, jar, None);
    assert_eq!(done.status, 303, "{}", done.text());
    jar.take(&done);
    let next = done.header("location").unwrap().to_owned();
    assert!(next.starts_with("/auth/connect?"), "{next}");
    let consent = page(w, "GET", &next, jar, None);
    assert_eq!(consent.status, 200, "{}", consent.text());
    consent
}

/// Percent-encodes a form value.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The consent form's fields, with the decision.
fn decide(w: &World, jar: &Jar, consent: &Reply, decision: &str) -> Reply {
    decide_on(w, jar, &consent.text(), decision)
}

/// The fields of a consent page's form, with the decision.
fn decide_on(w: &World, jar: &Jar, html: &str, decision: &str) -> Reply {
    let html = html.to_owned();
    let field = |name: &str| attribute(&html, &format!("name=\"{name}\""), "value");
    let form = format!(
        "space={}&integration={}&address={}&return={}&account={}&generation={}\
         &control={}&decision={decision}",
        field("space"),
        field("integration"),
        field("address"),
        encode(&field("return")),
        encode(&field("account")),
        field("generation"),
        encode(&field("control")),
    );
    page(w, "POST", "/auth/consent", jar, Some(&form))
}

/// The message of `integration.identity_invalid`, for a token that is
/// not genuine.
fn body_message_of_invalid(w: &World, socket: &Path) -> String {
    let answer = on_socket(
        socket,
        "POST",
        "/v1/integrations/gh/token",
        &token_body(Some("not-a-token")),
    );
    expect(w, &answer, 403, Some("integration.identity_invalid"));
    answer.1["message"].as_str().unwrap().to_owned()
}

/// The event log of the spaces, as their owner reads it, and the Hub's
/// database files as text, for G-8: tokens are kept sealed or in memory,
/// and are never written to an event.
fn event_log_and_database(w: &World, spaces: &[&str]) -> String {
    let alice = w.hub.token("alice");
    let mut text = String::new();
    for space in spaces {
        let events = w.api(
            "GET",
            &format!("/api/v1/spaces/{space}/events?limit=500"),
            &alice,
            None,
        );
        assert_eq!(events.status, 200, "{space}: {}", events.text());
        assert!(events.text().contains("\"kind\""), "{}", events.text());
        text.push_str(&events.text());
    }
    for file in ["hub.db", "hub.db-wal"] {
        let bytes = std::fs::read(w.hub.data_dir().join(file)).unwrap_or_default();
        text.push_str(&String::from_utf8_lossy(&bytes));
    }
    text
}

fn grant_viewer(w: &World, owner: &str, space: &str, user: &str) {
    w.hub
        .cli(
            owner,
            None,
            &[
                "access", "grant", "--user", user, "--role", "viewer", "--space", space,
            ],
            None,
        )
        .ok();
}

#[test]
fn g4_g5_a_viewers_token_and_when_it_stops() {
    let mut w = start("\n[access]\ncache_ttl = \"2s\"\nmax_stale = \"10s\"\n");
    create_integrations(&w);
    let alice = w.hub.token("alice");
    deploy_fixture(&w, "hub-socket", "alice", "viewer-token");
    deploy_fixture(&w, "hub-socket", "alice", "other-space");
    for space in ["viewer-token", "other-space"] {
        grant_viewer(&w, "alice", space, "bob");
    }
    // Who besides the owner controls the space: a person and a group.
    w.cli(
        "admin",
        &["admin", "groups", "create", "analysts", "--member", "bob"],
        None,
    )
    .ok();
    for (flag, name) in [("--user", "admin"), ("--group", "analysts")] {
        w.hub
            .cli(
                "alice",
                None,
                &[
                    "access",
                    "grant",
                    flag,
                    name,
                    "--role",
                    "collaborator",
                    "--space",
                    "viewer-token",
                ],
                None,
            )
            .ok();
    }

    // Attaching for viewers: the owner, with a recent sign-in.
    w.cli(
        "alice",
        &[
            "integrations",
            "attach",
            "viewer-token",
            "gh",
            "--as",
            "viewer",
        ],
        None,
    )
    .ok();
    let listed = w.api(
        "GET",
        "/api/v1/spaces/viewer-token/integrations",
        &alice,
        None,
    );
    assert_eq!(listed.json()[0]["as"], "viewer", "{}", listed.text());

    // Bob opens the space; the fixture shows its socket and his identity.
    let mut bob_hub = w.hub.browser_sign_in("bob", BOB_PASSWORD);
    let (_, bob_space) = w.hub.open_space("viewer-token", "/", &bob_hub);
    let seen = fixture(&w, "viewer-token", &bob_space, "/");
    let socket = PathBuf::from(seen["socket"].as_str().unwrap());
    let identity = seen["identity"].as_str().unwrap().to_owned();
    assert!(socket.ends_with("s"), "{socket:?}");

    // --- G-4: not connected, then connecting, then consent ---
    let answer = fixture(&w, "viewer-token", &bob_space, "/token/gh?back=/report");
    assert_eq!(answer["status"], 409, "{answer}");
    assert_eq!(code_of(&answer), "integration.not_connected");
    let url = answer["body"]["url"].as_str().unwrap().to_owned();
    assert!(
        url.starts_with(&format!("{}/auth/connect?", w.hub.hub_origin())),
        "{url}"
    );
    assert!(url.contains("return=%2Freport"), "{url}");
    w.si.with(|s| {
        s.account = Account {
            id: "2002".into(),
            name: "octo-bob".into(),
        };
        s.granted = Some("repo read:user".into());
    });
    let consent = connect_then_consent(&w, &mut bob_hub, &url);
    let html = consent.text();
    let first_consent_of_bob = html.clone();
    for wanted in [
        "viewer-token",
        "<strong>alice</strong>",
        "1 other person: <strong>admin</strong>",
        "the members of 1 group: <strong>analysts</strong>",
        "The Hub's administrators (1) can change it too",
        "octo-bob",
        "<dd>repo</dd>",
        "<dd>read:user</dd>",
        "This space will be able to do everything these scopes allow, as you.",
        "A token already handed out stays valid",
    ] {
        assert!(
            html.contains(wanted),
            "`{wanted}` is not on the consent page: {html}"
        );
    }
    // It cannot be framed, and runs nothing.
    assert_eq!(consent.header("x-frame-options"), Some("DENY"));
    assert!(
        consent
            .header("content-security-policy")
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    assert!(!html.contains("<script"));

    // With a connection and no grant: consent needed. Declining stores
    // nothing and returns to the fixture's address.
    let answer = fixture(&w, "viewer-token", &bob_space, "/token/gh");
    assert_eq!(code_of(&answer), "integration.consent_needed", "{answer}");
    let declined = decide(&w, &bob_hub, &consent, "decline");
    assert_eq!(declined.status, 303, "{}", declined.text());
    let back = declined.header("location").unwrap();
    assert!(
        back.starts_with("http://viewer-token.") && back.ends_with("/report"),
        "{back}"
    );
    let answer = fixture(&w, "viewer-token", &bob_space, "/token/gh");
    assert_eq!(code_of(&answer), "integration.consent_needed");
    let agreed = decide(&w, &bob_hub, &consent, "agree");
    assert_eq!(agreed.status, 303, "{}", agreed.text());
    let answer = fixture(&w, "viewer-token", &bob_space, "/token/gh");
    assert_eq!(answer["status"], 200, "{answer}");
    let bob_token = answer["body"]["access_token"].as_str().unwrap().to_owned();
    assert!(bob_token.starts_with(TOKEN_PREFIX));
    assert_eq!(answer["body"]["account"], "octo-bob");
    assert_eq!(answer["body"]["token_type"], "bearer");
    let grants = w.api("GET", "/api/v1/users/me/grants", &w.hub.token("bob"), None);
    assert_eq!(grants.status, 200, "{}", grants.text());
    assert_eq!(grants.json()[0]["space"], "viewer-token");
    // The account by its name, as §8 shows it; its id for matching.
    assert_eq!(grants.json()[0]["account"], "octo-bob", "{}", grants.text());
    assert_eq!(grants.json()[0]["account_id"], "2002", "{}", grants.text());
    assert!(
        grants.json()[0]["last_used_at"].is_string(),
        "{}",
        grants.text()
    );

    // A second viewer gets their own token.
    let mut alice_hub = w.hub.browser_sign_in("alice", ALICE_PASSWORD);
    let (_, alice_space) = w.hub.open_space("viewer-token", "/", &alice_hub);
    let answer = fixture(&w, "viewer-token", &alice_space, "/token/gh");
    w.si.with(|s| {
        s.account = Account {
            id: "1001".into(),
            name: "octo-alice".into(),
        };
    });
    let consent = connect_then_consent(&w, &mut alice_hub, answer["body"]["url"].as_str().unwrap());
    assert_eq!(decide(&w, &alice_hub, &consent, "agree").status, 303);
    let answer = fixture(&w, "viewer-token", &alice_space, "/token/gh");
    assert_eq!(answer["status"], 200, "{answer}");
    assert_ne!(answer["body"]["access_token"].as_str().unwrap(), bob_token);
    assert_eq!(answer["body"]["account"], "octo-alice");

    // --- the connect page trusts nothing in its address ---
    let good = local(&w, &url);
    let other_space = w
        .api("GET", "/api/v1/spaces/other-space", &alice, None)
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let this_space = w
        .api("GET", "/api/v1/spaces/viewer-token", &alice, None)
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let cleo_hub = {
        add_user(&w, "cleo", "publisher", "cleo has a long password");
        w.hub.browser_sign_in("cleo", "cleo has a long password")
    };
    // A space the user may not open.
    let refused = page(&w, "GET", &good, &cleo_hub, None);
    assert_eq!(refused.status, 404, "{}", refused.text());
    // An integration not attached for viewers.
    let refused = page(
        &w,
        "GET",
        &good.replace("integration=gh", "integration=o2"),
        &bob_hub,
        None,
    );
    assert_eq!(refused.status, 403, "{}", refused.text());
    // Another space's id with this space's address, where the other space
    // has the integration attached for viewers too: the address itself is
    // refused.
    w.cli(
        "alice",
        &[
            "integrations",
            "attach",
            "other-space",
            "gh",
            "--as",
            "viewer",
        ],
        None,
    )
    .ok();
    assert!(good.contains("&address="), "{good}");
    let refused = page(
        &w,
        "GET",
        &good.replace(&this_space, &other_space),
        &bob_hub,
        None,
    );
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(
        refused.text().contains("is not one of space"),
        "{}",
        refused.text()
    );
    // Bad `return` values.
    for bad in [
        "%2F%2Fevil.example",
        "%2F%5Cevil",
        "%2Fa%0Ab",
        "%2Fa%2F..%2F..%2Fother",
    ] {
        let path = format!("{}&return={bad}", good.split("&return=").next().unwrap());
        let refused = page(&w, "GET", &path, &bob_hub, None);
        assert_eq!(refused.status, 400, "{bad}: {}", refused.text());
        assert!(!refused.text().contains("evil.example\""));
    }
    // A forged consent for a space Cleo may not open stores nothing.
    let forged = page(
        &w,
        "POST",
        "/auth/consent",
        &cleo_hub,
        Some(&format!(
            "space={this_space}&integration=gh&address=&return=%2F&decision=agree"
        )),
    );
    assert_eq!(forged.status, 404, "{}", forged.text());
    // A consent posted from a foreign page is refused before it is read.
    let cookie = bob_hub.header();
    let foreign = http(
        w.hub.port,
        "POST",
        &w.hub.hub_host(),
        "/auth/consent",
        &[
            ("Cookie", cookie.as_str()),
            ("Origin", "https://evil.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(
            format!("space={this_space}&integration=gh&address=&return=%2F&decision=agree")
                .as_bytes(),
        ),
    );
    assert_eq!(foreign.status, 403, "{}", foreign.text());
    assert!(
        foreign.text().contains("auth.origin_refused") || foreign.text().contains("Origin"),
        "{}",
        foreign.text()
    );
    assert!(foreign.header("location").is_none());

    // --- identity tokens ---
    // The test itself speaks on the space's socket below. A socket
    // answers the space's user only, and only the `process` backend runs
    // content as the test's own user.
    let direct = !common::mechanism_only("the test speaks on a Hub socket as the space's user");
    let (bob_space, identity) = if direct {
        let socket_token = |identity: Option<&str>| {
            on_socket(
                &socket,
                "POST",
                "/v1/integrations/gh/token",
                &token_body(identity),
            )
        };
        expect(&w, &socket_token(Some(&identity)), 200, None);
        // Every identity token that gives nothing has the same answer (§5).
        let invalid = serde_json::json!({
            "code": "integration.identity_invalid",
            "message": body_message_of_invalid(&w, &socket),
        });
        let same_as_invalid = |answer: (u16, serde_json::Value)| {
            expect(&w, &answer, 403, Some("integration.identity_invalid"));
            assert_eq!(
                answer.1["message"],
                invalid["message"],
                "{}\nHub log:\n{}",
                answer.1,
                w.hub.log()
            );
        };
        for bad in [
            None,
            Some(format!("{identity}x")),
            Some(format!("x{identity}")),
        ] {
            same_as_invalid(socket_token(bad.as_deref()));
        }
        // One issued for another space.
        let (_, bob_other) = w.hub.open_space("other-space", "/", &bob_hub);
        let elsewhere = fixture(&w, "other-space", &bob_other, "/")["identity"]
            .as_str()
            .unwrap()
            .to_owned();
        same_as_invalid(socket_token(Some(&elsewhere)));
        // One whose content session was ended: setting the space's access
        // ends its content sessions.
        w.hub
            .cli(
                "alice",
                None,
                &["access", "visibility", "private", "--space", "viewer-token"],
                None,
            )
            .ok();
        same_as_invalid(socket_token(Some(&identity)));
        let (_, bob_space) = w.hub.open_space("viewer-token", "/", &bob_hub);
        let identity = fixture(&w, "viewer-token", &bob_space, "/")["identity"]
            .as_str()
            .unwrap()
            .to_owned();
        let socket_token = |identity: Option<&str>| {
            on_socket(
                &socket,
                "POST",
                "/v1/integrations/gh/token",
                &token_body(identity),
            )
        };
        expect(&w, &socket_token(Some(&identity)), 200, None);
        // The fixture without an identity token.
        let answer = fixture(&w, "viewer-token", &bob_space, "/token/gh?identity=0");
        assert_eq!(code_of(&answer), "integration.identity_invalid");

        // --- not attached; forged requests; limits ---
        let answer = on_socket(
            &socket,
            "POST",
            "/v1/integrations/o2/token",
            &token_body(Some(&identity)),
        );
        expect(&w, &answer, 403, Some("integration.not_attached"));
        let answer = on_socket(&socket, "POST", "/v1/integrations/nosuch/token", b"{}");
        expect(&w, &answer, 403, None);
        let answer = on_socket(
            &socket,
            "POST",
            "/v1/integrations/gh/token",
            b"{\"identity\":1}",
        );
        expect(&w, &answer, 400, Some("request.invalid"));
        let answer = on_socket(
            &socket,
            "POST",
            "/v1/integrations/gh/token",
            format!(r#"{{"identity":"{identity}","return":"//evil.example"}}"#).as_bytes(),
        );
        expect(&w, &answer, 400, Some("request.invalid"));
        let big = vec![b' '; 17 * 1024];
        let answer = on_socket(&socket, "POST", "/v1/integrations/gh/token", &big);
        expect(&w, &answer, 413, Some("request.too_large"));
        std::thread::sleep(Duration::from_secs(3));
        let statuses: Vec<u16> = (0..40)
            .map(|_| on_socket_at_once(&socket, "GET", "/v1/space", b"").0)
            .collect();
        assert!(
            statuses.contains(&429),
            "{statuses:?}\nHub log:\n{}",
            w.hub.log()
        );
        assert!(
            statuses.iter().take(15).all(|s| *s == 403),
            "{statuses:?}\nHub log:\n{}",
            w.hub.log()
        );
        std::thread::sleep(Duration::from_secs(3));
        (bob_space, identity)
    } else {
        (bob_space, identity)
    };

    // --- a restart of the Hub: the same socket answers again ---
    w.hub.stop();
    w.hub.start();
    let answer = fixture(&w, "viewer-token", &bob_space, "/token/gh");
    assert_eq!(answer["status"], 200, "{answer}\n{}", w.hub.log());

    // --- G-5: each lapse stops the token ---
    let bob = w.hub.token("bob");
    let ask = || fixture(&w, "viewer-token", &bob_space, "/token/gh");
    // Withdrawn.
    let grant_id = w.api("GET", "/api/v1/users/me/grants", &bob, None).json()[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let withdrawn = w
        .cli(
            "bob",
            &["integrations", "grants", "--withdraw", &grant_id],
            None,
        )
        .ok();
    assert!(
        withdrawn.stdout.contains("stays valid at the service"),
        "{}",
        withdrawn.stdout
    );
    assert_eq!(code_of(&ask()), "integration.consent_needed");
    let agree_again = |w: &World, jar: &mut Jar| {
        let url = ask()["body"]["url"].as_str().unwrap().to_owned();
        let consent = connect_then_consent(w, jar, &url);
        assert_eq!(decide(w, jar, &consent, "agree").status, 303);
        assert_eq!(ask()["status"], 200);
    };
    agree_again(&w, &mut bob_hub);
    // Another external account.
    w.si.with(|s| {
        s.account = Account {
            id: "2003".into(),
            name: "octo-bob-2".into(),
        };
    });
    let started = page(&w, "POST", "/auth/integrations/gh/connect", &bob_hub, None);
    bob_hub.take(&started);
    let back = w.si.authorize(started.header("location").unwrap());
    let confirm = page(&w, "GET", &local(&w, &back), &bob_hub, None);
    bob_hub.take(&confirm);
    assert_eq!(
        page(&w, "POST", "/auth/integrations/gh/confirm", &bob_hub, None).status,
        303
    );
    assert_eq!(code_of(&ask()), "integration.consent_needed");
    // The consent page he saw before showed his other account: agreeing
    // to it now stores nothing, and he is shown the page again.
    let stale = decide_on(&w, &bob_hub, &first_consent_of_bob, "agree");
    assert_eq!(stale.status, 303, "{}", stale.text());
    assert!(
        stale
            .header("location")
            .unwrap()
            .starts_with("/auth/connect?"),
        "{:?}",
        stale.header("location")
    );
    assert_eq!(code_of(&ask()), "integration.consent_needed");
    agree_again(&w, &mut bob_hub);
    // Other scopes for the same account.
    w.si.with(|s| s.granted = Some("repo".into()));
    let started = page(&w, "POST", "/auth/integrations/gh/connect", &bob_hub, None);
    bob_hub.take(&started);
    let back = w.si.authorize(started.header("location").unwrap());
    let confirm = page(&w, "GET", &local(&w, &back), &bob_hub, None);
    bob_hub.take(&confirm);
    assert_eq!(
        page(&w, "POST", "/auth/integrations/gh/confirm", &bob_hub, None).status,
        303
    );
    assert_eq!(code_of(&ask()), "integration.consent_needed");
    agree_again(&w, &mut bob_hub);
    // Disconnected.
    w.cli("bob", &["integrations", "disconnect", "gh"], None)
        .ok();
    assert_eq!(code_of(&ask()), "integration.not_connected");
    agree_again(&w, &mut bob_hub);
    // The integration's scopes change.
    w.cli(
        "admin",
        &[
            "admin",
            "integrations",
            "update",
            "gh",
            "--scope",
            "repo",
            "--scope",
            "gist",
        ],
        None,
    )
    .ok();
    assert_eq!(code_of(&ask()), "integration.reconnect_needed");
    w.si.with(|s| s.granted = Some("repo gist".into()));
    agree_again(&w, &mut bob_hub);
    if direct {
        // Bob loses his access to the space; then his account is disabled.
        w.hub
            .cli(
                "alice",
                None,
                &[
                    "access",
                    "revoke",
                    "--user",
                    "bob",
                    "--space",
                    "viewer-token",
                ],
                None,
            )
            .ok();
        // The proxy refuses Bob now; his identity token is refused on the
        // socket within the cache's time.
        let answer = w
            .hub
            .wait_for("the access to lapse", Duration::from_secs(10), || {
                let answer = on_socket(
                    &socket,
                    "POST",
                    "/v1/integrations/gh/token",
                    &token_body(Some(&identity)),
                );
                (answer.0 != 200).then_some(answer)
            });
        expect(&w, &answer, 403, Some("integration.identity_invalid"));
        // The same answer as for a token that is not genuine (§5).
        assert_eq!(
            answer.1["message"].as_str(),
            Some(body_message_of_invalid(&w, &socket).as_str())
        );
        grant_viewer(&w, "alice", "viewer-token", "bob");
        let (_, bob_space) = w.hub.open_space("viewer-token", "/", &bob_hub);
        let identity = fixture(&w, "viewer-token", &bob_space, "/")["identity"]
            .as_str()
            .unwrap()
            .to_owned();
        let answer = on_socket(
            &socket,
            "POST",
            "/v1/integrations/gh/token",
            &token_body(Some(&identity)),
        );
        expect(&w, &answer, 200, None);
        // Disabling the account also ends its sessions and content sessions.
        w.cli(
            "admin",
            &["admin", "users", "update", "bob", "--disable"],
            None,
        )
        .ok();
        let answer = w
            .hub
            .wait_for("the account to be off", Duration::from_secs(10), || {
                let answer = on_socket(
                    &socket,
                    "POST",
                    "/v1/integrations/gh/token",
                    &token_body(Some(&identity)),
                );
                (answer.0 != 200).then_some(answer)
            });
        expect(&w, &answer, 403, Some("integration.identity_invalid"));
        // Detached; then the integration is removed.
        w.cli(
            "alice",
            &["integrations", "detach", "viewer-token", "gh"],
            None,
        )
        .ok();
        let answer = on_socket(
            &socket,
            "POST",
            "/v1/integrations/gh/token",
            &token_body(Some(&identity)),
        );
        expect(&w, &answer, 403, Some("integration.not_attached"));
        w.cli(
            "alice",
            &[
                "integrations",
                "attach",
                "viewer-token",
                "gh",
                "--as",
                "viewer",
            ],
            None,
        )
        .ok();
        w.cli(
            "admin",
            &["admin", "integrations", "delete", "gh", "--yes"],
            None,
        )
        .ok();
        let answer = on_socket(
            &socket,
            "POST",
            "/v1/integrations/gh/token",
            &token_body(Some(&identity)),
        );
        expect(&w, &answer, 403, Some("integration.not_attached"));
    }
    // --- G-8: no token outside the answers on Hub sockets ---
    let mut outside = w.seen.0.borrow().clone();
    // The fixture's answers carry tokens by design: they are the answers
    // on the Hub socket, passed on.
    outside = outside
        .lines()
        .filter(|l| !l.contains("\"access_token\""))
        .collect::<Vec<_>>()
        .join("\n");
    outside.push_str(&w.hub.log());
    outside.push_str(&event_log_and_database(
        &w,
        &["viewer-token", "other-space"],
    ));
    assert_eq!(tokens_in(&outside), Vec::<String>::new());
}

/// Starts a run of the job and returns what its script printed about
/// the owner's token.
fn owner_run(w: &World, profile: &str, space: &str) -> String {
    let ran = w.cli(profile, &["run", space, "--follow"], None);
    ran.stdout
        .lines()
        .find(|l| l.starts_with("OWNER-TOKEN"))
        .unwrap_or_else(|| panic!("no answer in the run's output:\n{}", ran.all()))
        .to_owned()
}

#[test]
fn g6_g7_service_and_owner_tokens_and_the_spaces_own_state() {
    let mut w = start("");
    create_integrations(&w);
    let alice = w.hub.token("alice");
    let made = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(&format!(
            r#"{{"name":"svc","template":"oauth2","kind":"service","authorize_url":"{0}/o2/authorize","token_url":"{0}/o2/token","userinfo_url":"{0}/o2/userinfo","client_id":"svc-client","client_secret":"{1}","scopes":["files"]}}"#,
            w.si.base(),
            standin::CLIENT_SECRET
        )),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    deploy_fixture(&w, "hub-socket", "alice", "viewer-token");
    deploy_fixture(&w, "hub-socket-job", "alice", "owner-job");

    // --- service: an administrator attaches it, an owner may not ---
    let attach = |token: &str, space: &str, name: &str, way: &str| {
        w.api(
            "PUT",
            &format!("/api/v1/spaces/{space}/integrations/{name}"),
            token,
            Some(&format!(r#"{{"as":"{way}"}}"#)),
        )
    };
    let refused = attach(&alice, "viewer-token", "svc", "service");
    assert_eq!(
        (refused.status, code(&refused).as_str()),
        (403, "auth.forbidden")
    );
    let attached = attach(&w.admin, "viewer-token", "svc", "service");
    assert_eq!(attached.status, 200, "{}", attached.text());
    let mut alice_hub = w.hub.browser_sign_in("alice", ALICE_PASSWORD);
    let (_, alice_space) = w.hub.open_space("viewer-token", "/", &alice_hub);
    let answer = fixture(&w, "viewer-token", &alice_space, "/token/svc?identity=0");
    assert_eq!(answer["status"], 200, "{answer}");
    let service_token = answer["body"]["access_token"].as_str().unwrap().to_owned();
    assert!(service_token.starts_with(TOKEN_PREFIX));
    assert_eq!(answer["body"]["account"], "svc");
    // The service's token is kept in memory only.
    for file in ["hub.db", "hub.db-wal"] {
        let bytes = std::fs::read(w.hub.data_dir().join(file)).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(&service_token),
            "the token is in {file}"
        );
    }

    // The space's owner may detach it (§6); a collaborator may not.
    let detach = |token: &str| {
        w.api(
            "DELETE",
            "/api/v1/spaces/viewer-token/integrations/svc",
            token,
            None,
        )
    };
    w.hub
        .cli(
            "alice",
            None,
            &[
                "access",
                "grant",
                "--user",
                "bob",
                "--role",
                "collaborator",
                "--space",
                "viewer-token",
            ],
            None,
        )
        .ok();
    let refused = detach(&w.hub.token("bob"));
    assert_eq!(
        (refused.status, code(&refused).as_str()),
        (403, "auth.forbidden")
    );
    let detached = detach(&alice);
    assert_eq!(detached.status, 204, "{}", detached.text());
    let (_, alice_space) = w.hub.open_space("viewer-token", "/", &alice_hub);
    let answer = fixture(&w, "viewer-token", &alice_space, "/token/svc?identity=0");
    assert_eq!(
        (answer["status"].as_u64(), code_of(&answer).as_str()),
        (Some(403), "integration.not_attached")
    );

    // --- owner: a job only, with the owner's connection ---
    let refused = attach(&alice, "viewer-token", "gh", "owner");
    assert_eq!(
        (refused.status, code(&refused).as_str()),
        (409, "integration.attach_refused")
    );
    let refused = attach(&alice, "owner-job", "gh", "owner");
    assert_eq!(
        (refused.status, code(&refused).as_str()),
        (409, "integration.attach_refused"),
        "without a connection"
    );
    w.si.with(|s| {
        s.account = Account {
            id: "1001".into(),
            name: "octo-alice".into(),
        };
        s.granted = Some("repo read:user".into());
    });
    let confirm = w.connect(&mut alice_hub, "gh");
    assert_eq!(confirm.status, 200, "{}", confirm.text());
    let done = w.page("POST", "/auth/integrations/gh/confirm", &alice_hub, None);
    assert_eq!(done.status, 303, "{}", done.text());
    // A token that is not from a sign-in in person may not attach.
    let ci = w.api(
        "POST",
        "/api/v1/tokens",
        &alice,
        Some(r#"{"label":"ci","scopes":["deploy"]}"#),
    );
    assert_eq!(ci.status, 201, "{}", ci.text());
    let ci = ci.json()["value"].as_str().unwrap().to_owned();
    let refused = attach(&ci, "owner-job", "gh", "owner");
    assert_eq!(
        (refused.status, code(&refused).as_str()),
        (403, "auth.recent_signin_required")
    );
    // The CLI shows the state and asks first, also on the first attach.
    let attached = w
        .cli(
            "alice",
            &["integrations", "attach", "owner-job", "gh", "--as", "owner"],
            Some("y\n"),
        )
        .ok();
    assert!(
        attached.stderr.contains("The state of space `owner-job`"),
        "{}",
        attached.all()
    );
    let first = owner_run(&w, "alice", "owner-job");
    assert!(first.starts_with("OWNER-TOKEN ok "), "{first}");
    assert!(first.ends_with(" octo-alice"), "{first}");

    // A collaborator's changes need the owner's approval.
    w.hub
        .cli(
            "alice",
            None,
            &[
                "access",
                "grant",
                "--user",
                "bob",
                "--role",
                "collaborator",
                "--space",
                "owner-job",
            ],
            None,
        )
        .ok();
    let needs = "OWNER-TOKEN refused 409 integration.owner_approval_needed";
    // The CLI shows what changed and who changed it, and asks first.
    // It names what changed (L4 of the second review): the version's
    // number, and the names, not the values, of settings and secrets.
    let approve = |w: &World, what: &str| {
        let approved = w
            .cli(
                "alice",
                &["integrations", "approve", "owner-job"],
                Some("y\n"),
            )
            .ok();
        assert!(
            approved.stderr.contains("changed by bob") && approved.stderr.contains(what),
            "{what}: {}",
            approved.all()
        );
        assert!(owner_run(w, "alice", "owner-job").starts_with("OWNER-TOKEN ok"));
    };
    // A collaborator may not attach the owner's token.
    let refused = attach(&w.hub.token("bob"), "owner-job", "gh", "owner");
    assert_eq!(
        (refused.status, code(&refused).as_str()),
        (403, "auth.forbidden")
    );
    // A secret.
    w.cli(
        "bob",
        &["secrets", "set", "API_KEY", "-s", "owner-job"],
        Some("value\n"),
    )
    .ok();
    assert_eq!(owner_run(&w, "alice", "owner-job"), needs);
    // Attaching it again as the owner's approves nothing; nor does
    // detaching it and attaching it again (M1 of the second review), nor
    // attaching another integration: the approval is the space's.
    w.cli(
        "alice",
        &[
            "integrations",
            "attach",
            "owner-job",
            "gh",
            "--as",
            "owner",
            "--yes",
        ],
        None,
    )
    .ok();
    assert_eq!(owner_run(&w, "alice", "owner-job"), needs);
    w.cli(
        "alice",
        &["integrations", "detach", "owner-job", "gh"],
        None,
    )
    .ok();
    w.cli(
        "alice",
        &[
            "integrations",
            "attach",
            "owner-job",
            "gh",
            "--as",
            "owner",
            "--yes",
        ],
        None,
    )
    .ok();
    assert_eq!(owner_run(&w, "alice", "owner-job"), needs);
    // Attaching as the owner's carries the state the owner saw.
    let fresh = w.hub.token("alice");
    let without = attach(&fresh, "owner-job", "gh", "owner");
    assert_eq!(
        (without.status, code(&without).as_str()),
        (400, "request.invalid"),
        "{}",
        without.text()
    );
    let other_state = w.api(
        "PUT",
        "/api/v1/spaces/owner-job/integrations/gh",
        &fresh,
        Some(r#"{"as":"owner","state":"0000"}"#),
    );
    assert_eq!(
        (other_state.status, code(&other_state).as_str()),
        (409, "conflict.revision"),
        "{}",
        other_state.text()
    );
    assert_eq!(owner_run(&w, "alice", "owner-job"), needs);
    // Not answering the question approves nothing.
    let declined = w.cli(
        "alice",
        &["integrations", "approve", "owner-job"],
        Some("\n"),
    );
    assert_ne!(declined.code, 0, "{}", declined.all());
    assert_eq!(owner_run(&w, "alice", "owner-job"), needs);
    // The API approves only the state the owner saw.
    let fresh = w.hub.token("alice");
    let shown = w
        .api("GET", "/api/v1/spaces/owner-job", &fresh, None)
        .json();
    let seen = shown["owner_approval"]["current_state"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        shown["owner_approval"]["changed"][0]["part"], "secrets",
        "{shown}"
    );
    assert_eq!(
        shown["owner_approval"]["changed"][0]["by"], "bob",
        "{shown}"
    );
    assert_eq!(
        shown["owner_approval"]["changed"][0]["names"],
        serde_json::json!(["API_KEY"]),
        "{shown}"
    );
    w.cli(
        "bob",
        &["secrets", "set", "OTHER_KEY", "-s", "owner-job"],
        Some("value\n"),
    )
    .ok();
    let stale = w.api(
        "POST",
        "/api/v1/spaces/owner-job/owner-approval",
        &fresh,
        Some(&format!(r#"{{"state":"{seen}"}}"#)),
    );
    assert_eq!(
        (stale.status, code(&stale).as_str()),
        (409, "conflict.revision"),
        "{}",
        stale.text()
    );
    assert_eq!(owner_run(&w, "alice", "owner-job"), needs);
    // Approving: not by a collaborator; not with a token from automation.
    let refused = w.api(
        "POST",
        "/api/v1/spaces/owner-job/owner-approval",
        &w.hub.token("bob"),
        Some(&format!(r#"{{"state":"{seen}"}}"#)),
    );
    assert_eq!(
        (refused.status, code(&refused).as_str()),
        (403, "auth.forbidden")
    );
    let refused = w.api(
        "POST",
        "/api/v1/spaces/owner-job/owner-approval",
        &ci,
        Some(&format!(r#"{{"state":"{seen}"}}"#)),
    );
    assert_eq!(
        (refused.status, code(&refused).as_str()),
        (403, "auth.recent_signin_required")
    );
    approve(&w, "API_KEY, OTHER_KEY");
    // A launch setting.
    w.cli(
        "bob",
        &["settings", "set", "launch.env.MODE=x", "-s", "owner-job"],
        None,
    )
    .ok();
    assert_eq!(owner_run(&w, "alice", "owner-job"), needs);
    approve(&w, "launch.env.MODE");
    // A deployment.
    let dir = w.hub.dir.path().join("projects").join("owner-job");
    std::fs::write(dir.join("extra.txt"), "a change").unwrap();
    let deployed = w.hub.cli("bob", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    assert_eq!(owner_run(&w, "alice", "owner-job"), needs);
    approve(&w, " is active");
    // A rollback.
    let rolled = w.hub.cli("bob", Some(&dir), &["rollback", "1"], None);
    assert_eq!(rolled.code, 0, "{}", rolled.all());
    assert_eq!(owner_run(&w, "alice", "owner-job"), needs);
    approve(&w, "; version 1 is active");
    // The owner's own change keeps it approved.
    w.cli(
        "alice",
        &["settings", "set", "launch.env.MODE=y", "-s", "owner-job"],
        None,
    )
    .ok();
    assert!(owner_run(&w, "alice", "owner-job").starts_with("OWNER-TOKEN ok"));
    // So does the owner's own deployment.
    std::fs::write(dir.join("extra.txt"), "the owner's change").unwrap();
    let deployed = w.hub.cli("alice", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    assert!(owner_run(&w, "alice", "owner-job").starts_with("OWNER-TOKEN ok"));
    let space = w
        .api("GET", "/api/v1/spaces/owner-job", &alice, None)
        .json();
    assert_eq!(space["owner_approval"]["approved"], true, "{space}");
    let as_bob = w
        .api("GET", "/api/v1/spaces/owner-job", &w.hub.token("bob"), None)
        .json();
    assert!(as_bob.get("owner_approval").is_none(), "{as_bob}");
    // The owner's account disabled.
    w.cli(
        "admin",
        &["admin", "users", "update", "alice", "--disable"],
        None,
    )
    .ok();
    let ran = w.cli("admin", &["run", "owner-job", "--follow"], None);
    assert!(ran.stdout.contains(needs), "{}", ran.all());
    w.cli(
        "admin",
        &["admin", "users", "update", "alice", "--enable"],
        None,
    )
    .ok();

    // --- G-7: the space's own state ---
    let alice_hub = w.hub.browser_sign_in("alice", ALICE_PASSWORD);
    w.hub
        .login("alice", "alice", ALICE_PASSWORD, None, false)
        .ok();
    let (_, alice_space) = w.hub.open_space("viewer-token", "/", &alice_hub);
    let answer = fixture(&w, "viewer-token", &alice_space, "/own");
    assert_eq!(
        (answer["status"].as_u64(), code_of(&answer).as_str()),
        (Some(403), "hub.self_access_off")
    );
    let refused = w.cli(
        "bob",
        &["settings", "-s", "viewer-token", "--self-access", "on"],
        None,
    );
    assert_ne!(refused.code, 0);
    // A change that is refused for another of its fields switches
    // nothing on.
    let owner_token = w.hub.token("alice");
    let shown = w
        .api("GET", "/api/v1/spaces/viewer-token", &owner_token, None)
        .json();
    let revision = shown["revision"].to_string();
    let bearer = format!("Bearer {owner_token}");
    let patched = http(
        w.hub.port,
        "PATCH",
        &w.hub.hub_host(),
        "/api/v1/spaces/viewer-token",
        &[
            ("Authorization", bearer.as_str()),
            ("If-Match", revision.as_str()),
            ("Content-Type", "application/json"),
        ],
        Some(br#"{"self_access":true,"title":"atitle"}"#),
    );
    assert_eq!(
        (patched.status, patched.json()["code"].as_str()),
        (400, Some("request.invalid")),
        "{}",
        patched.text()
    );
    // All or nothing (M2 of the fourth review): settings that restart the
    // instances are not taken with a title, and a stale revision stores
    // neither; nothing is stored or started.
    let patch = |if_match: &str, body: &[u8]| {
        http(
            w.hub.port,
            "PATCH",
            &w.hub.hub_host(),
            "/api/v1/spaces/viewer-token",
            &[
                ("Authorization", bearer.as_str()),
                ("If-Match", if_match),
                ("Content-Type", "application/json"),
            ],
            Some(body),
        )
    };
    let mixed = patch(
        &revision,
        br#"{"title":"mixed","settings":{"launch":{"env":{"MIXED":"1"}}}}"#,
    );
    assert_eq!(
        (mixed.status, mixed.json()["code"].as_str()),
        (400, Some("request.invalid")),
        "{}",
        mixed.text()
    );
    assert!(
        mixed.text().contains("nothing was changed"),
        "{}",
        mixed.text()
    );
    let stale_revision = (shown["revision"].as_i64().unwrap() - 1).to_string();
    let stale = patch(
        &stale_revision,
        br#"{"title":"stale","settings":{"capacity":{"max_instances":3}}}"#,
    );
    assert_eq!(
        (stale.status, stale.json()["code"].as_str()),
        (409, Some("conflict.revision")),
        "{}",
        stale.text()
    );
    let after = w
        .api("GET", "/api/v1/spaces/viewer-token", &owner_token, None)
        .json();
    assert_eq!(after["revision"], shown["revision"], "{after}");
    assert_eq!(after["title"], shown["title"], "{after}");
    assert_eq!(after["settings"], shown["settings"], "{after}");
    let answer = fixture(&w, "viewer-token", &alice_space, "/own");
    assert_eq!(
        (answer["status"].as_u64(), code_of(&answer).as_str()),
        (Some(403), "hub.self_access_off")
    );
    w.cli(
        "alice",
        &["settings", "-s", "viewer-token", "--self-access", "on"],
        None,
    )
    .ok();
    let answer = fixture(&w, "viewer-token", &alice_space, "/own");
    assert_eq!(answer["status"], 200, "{answer}");
    assert_eq!(answer["body"]["name"], "viewer-token");
    assert_eq!(answer["body"]["self_access"], true);
    let instances = fixture(&w, "viewer-token", &alice_space, "/own/instances");
    assert_eq!(instances["status"], 200, "{instances}");
    assert!(!instances["body"].as_array().unwrap().is_empty());
    let versions = fixture(&w, "viewer-token", &alice_space, "/own/versions");
    assert_eq!(versions["status"], 200, "{versions}");
    assert!(!versions.to_string().contains("owner-job"));
    // A run of a service is refused.
    let cookie = alice_space.header();
    let posted = http(
        w.hub.port,
        "POST",
        &w.hub.space_host("viewer-token"),
        "/own/runs",
        &[("Cookie", cookie.as_str())],
        Some(b""),
    );
    assert_eq!(posted.status, 200, "{}", posted.text());
    assert_eq!(
        (
            posted.json()["status"].as_u64(),
            code_of(&posted.json()).as_str()
        ),
        (Some(400), "request.invalid"),
        "{}",
        posted.text()
    );

    // An instance of another space cannot use this space's socket: the
    // socket is served to the space's user only, which the process
    // backend cannot tell apart; the systemd host tests show it.
    if !common::mechanism_only("the test speaks on a Hub socket as the space's user") {
        let restarted_socket = PathBuf::from(
            fixture(&w, "viewer-token", &alice_space, "/")["socket"]
                .as_str()
                .unwrap(),
        );
        w.hub.stop();
        w.hub.start();
        let answer = on_socket(&restarted_socket, "GET", "/v1/space", b"");
        expect(&w, &answer, 200, None);
    }

    // --- G-8 ---
    let mut outside = w.seen.0.borrow().clone();
    outside = outside
        .lines()
        .filter(|l| !l.contains("\"access_token\""))
        .collect::<Vec<_>>()
        .join("\n");
    outside.push_str(&w.hub.log());
    outside.push_str(&event_log_and_database(&w, &["viewer-token", "owner-job"]));
    assert_eq!(tokens_in(&outside), Vec::<String>::new());
}

/// Connects alice's account at `gh` through the browser pages.
fn connect_alice(w: &World) {
    let mut alice_hub = w.hub.browser_sign_in("alice", ALICE_PASSWORD);
    w.si.with(|s| {
        s.account = Account {
            id: "1001".into(),
            name: "octo-alice".into(),
        };
        s.granted = Some("repo read:user".into());
    });
    let confirm = w.connect(&mut alice_hub, "gh");
    assert_eq!(confirm.status, 200, "{}", confirm.text());
    let done = w.page("POST", "/auth/integrations/gh/confirm", &alice_hub, None);
    assert_eq!(done.status, 303, "{}", done.text());
}

/// A job of the `hub-socket-job` fixture whose runs may overlap.
fn deploy_overlapping_job(w: &World, owner: &str, space: &str) -> PathBuf {
    let dir = project(&w.hub, "hub-socket-job", space);
    w.hub.cli(owner, Some(&dir), &["init"], None).ok();
    let file = dir.join("openseat.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    let text = if text.contains("[job]") {
        text.replace("[job]", "[job]\nconcurrency = \"allow\"")
    } else {
        format!("{text}\n[job]\nconcurrency = \"allow\"\n")
    };
    std::fs::write(&file, text).unwrap();
    let deployed = w.hub.cli(owner, Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    dir
}

/// Waits until the run of the `hub-socket-job` fixture holds, and
/// returns its Hub socket, which it printed.
fn held_socket(w: &World, token: &str, id: &str) -> PathBuf {
    w.hub
        .wait_for("the run to hold", Duration::from_secs(60), || {
            let log = w.api("GET", &format!("/api/v1/runs/{id}/log"), token, None);
            log.text()
                .lines()
                .find_map(|l| l.split("HOLDING ").nth(1))
                .map(|p| {
                    let end = p
                        .find(|c: char| c == '"' || c == '\\' || c.is_whitespace())
                        .unwrap_or(p.len());
                    PathBuf::from(&p[..end])
                })
        })
}

/// The data directory of the space, which the held run of the
/// `hub-socket-job` fixture printed after its socket.
fn held_data_dir(w: &World, token: &str, id: &str) -> PathBuf {
    let log = w.api("GET", &format!("/api/v1/runs/{id}/log"), token, None);
    let line = log
        .text()
        .lines()
        .find_map(|l| l.split("HOLDING ").nth(1).map(str::to_owned))
        .unwrap_or_else(|| panic!("the run did not hold: {}", log.text()));
    let data = line
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("no data directory in {line}"));
    let end = data.find(['"', '\\']).unwrap_or(data.len());
    PathBuf::from(&data[..end])
}

/// Waits until the run is in `state`.
fn wait_for_run(w: &World, token: &str, id: &str, state: &str) {
    for _ in 0..600 {
        let run = w.api("GET", &format!("/api/v1/runs/{id}"), token, None);
        if run.json()["state"] == state {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let last = w.api("GET", &format!("/api/v1/runs/{id}"), token, None);
    panic!("run {id} did not reach `{state}`: {}", last.text());
}

/// H1 of the review: a run of a version the owner never approved, next to
/// a run of the approved one, must not get the owner's token through that
/// run's socket. The decision is the space's: while such a run exists, no
/// socket of the space gives the owner's token.
#[test]
fn a_run_of_an_unapproved_version_keeps_the_owners_token_from_every_run() {
    let w = start("");
    create_integrations(&w);
    let dir = deploy_overlapping_job(&w, "alice", "overlap");
    connect_alice(&w);
    w.cli(
        "alice",
        &[
            "integrations",
            "attach",
            "overlap",
            "gh",
            "--as",
            "owner",
            "--yes",
        ],
        None,
    )
    .ok();
    assert!(owner_run(&w, "alice", "overlap").starts_with("OWNER-TOKEN ok "));
    w.hub
        .cli(
            "alice",
            None,
            &[
                "access",
                "grant",
                "--user",
                "bob",
                "--role",
                "collaborator",
                "--space",
                "overlap",
            ],
            None,
        )
        .ok();
    // Bob deploys version 2, which holds its runs, and starts one.
    std::fs::write(dir.join("hold"), "").unwrap();
    let deployed = w.hub.cli("bob", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    let bob = w.hub.token("bob");
    let started = w.api("POST", "/api/v1/spaces/overlap/runs", &bob, Some("{}"));
    assert_eq!(started.status, 202, "{}", started.text());
    let held = started.json()["id"].as_str().unwrap().to_owned();
    wait_for_run(&w, &bob, &held, "running");

    // With self-access on, a run starts another run of its job through
    // its socket: trigger `self`. The test speaks on the socket itself,
    // which only the `process` backend allows; elsewhere only the part
    // that needs no socket runs.
    let socket = held_socket(&w, &bob, &held);
    assert!(socket.exists(), "{socket:?}");
    if common::mechanism_only("the test speaks on a Hub socket as the space's user") {
        let rolled = w.hub.cli("bob", Some(&dir), &["rollback", "1"], None);
        assert_eq!(rolled.code, 0, "{}", rolled.all());
        let alice = w.hub.token("alice");
        let space = w.api("GET", "/api/v1/spaces/overlap", &alice, None).json();
        assert_eq!(space["owner_approval"]["approved"], true, "{space}");
        let needed = "OWNER-TOKEN refused 409 integration.owner_approval_needed";
        assert_eq!(owner_run(&w, "alice", "overlap"), needed);
        let cancelled = w.api("POST", &format!("/api/v1/runs/{held}/cancel"), &bob, None);
        assert_eq!(cancelled.status, 202, "{}", cancelled.text());
        wait_for_run(&w, &bob, &held, "cancelled");
        assert!(owner_run(&w, "alice", "overlap").starts_with("OWNER-TOKEN ok "));
        return;
    }
    let answer = on_socket(&socket, "POST", "/v1/space/runs", b"");
    expect(&w, &answer, 403, Some("hub.self_access_off"));
    w.cli(
        "alice",
        &["settings", "-s", "overlap", "--self-access", "on"],
        None,
    )
    .ok();
    let answer = on_socket(&socket, "POST", "/v1/space/runs", b"");
    expect(&w, &answer, 201, None);
    let body = answer.1;
    assert_eq!(body["trigger"], "self", "{body}");
    let by_itself = body["id"].as_str().unwrap().to_owned();
    // Cancelled once it holds.
    held_socket(&w, &bob, &by_itself);
    let cancelled = w.api(
        "POST",
        &format!("/api/v1/runs/{by_itself}/cancel"),
        &bob,
        None,
    );
    assert_eq!(cancelled.status, 202, "{}", cancelled.text());
    wait_for_run(&w, &bob, &by_itself, "cancelled");
    // Bob rolls back to version 1: the space's current state is the one
    // the owner approved again.
    let rolled = w.hub.cli("bob", Some(&dir), &["rollback", "1"], None);
    assert_eq!(rolled.code, 0, "{}", rolled.all());
    let alice = w.hub.token("alice");
    let space = w.api("GET", "/api/v1/spaces/overlap", &alice, None).json();
    assert_eq!(space["owner_approval"]["approved"], true, "{space}");
    // A run of version 1 is refused while the run of version 2 lasts: the
    // latter could ask on the former's socket.
    let needed = "OWNER-TOKEN refused 409 integration.owner_approval_needed";
    assert_eq!(owner_run(&w, "alice", "overlap"), needed);
    // The unapproved run's own socket is refused too.
    let answer = on_socket(&socket, "POST", "/v1/integrations/gh/token", b"{}");
    expect(&w, &answer, 409, Some("integration.owner_approval_needed"));
    // A run of version 1 that holds, and the run of version 2 asking on its
    // socket: the `process` backend runs both as the Hub's user, so the one
    // reaches the other's socket, as units of one space can on `systemd`.
    // Refused, because the decision is the space's.
    let data = held_data_dir(&w, &bob, &held);
    std::fs::write(data.join("hold"), "").unwrap();
    let approved = w.api("POST", "/api/v1/spaces/overlap/runs", &alice, Some("{}"));
    assert_eq!(approved.status, 202, "{}", approved.text());
    let approved = approved.json()["id"].as_str().unwrap().to_owned();
    let approved_socket = held_socket(&w, &alice, &approved);
    let unit = socket
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    std::fs::write(
        data.join(format!("ask-{unit}")),
        approved_socket.to_str().unwrap(),
    )
    .unwrap();
    let asked = w
        .hub
        .wait_for("the run to ask", Duration::from_secs(60), || {
            let log = w.api("GET", &format!("/api/v1/runs/{held}/log"), &bob, None);
            log.text()
                .lines()
                .find_map(|l| l.split("ASKED ").nth(1).map(str::to_owned))
        });
    assert!(
        asked.starts_with("refused 409 integration.owner_approval_needed"),
        "{asked}"
    );
    std::fs::remove_file(data.join("hold")).unwrap();
    for (id, token) in [(&approved, &alice), (&held, &bob)] {
        let cancelled = w.api("POST", &format!("/api/v1/runs/{id}/cancel"), token, None);
        assert_eq!(cancelled.status, 202, "{}", cancelled.text());
        wait_for_run(&w, token, id, "cancelled");
    }
    assert!(owner_run(&w, "alice", "overlap").starts_with("OWNER-TOKEN ok "));
}

/// An instance started for one user (`identity = "start"`) is sent the
/// identity token of the request's viewer like any other (§5, M5 of the
/// second review): it obtains its viewer's token with it, its bound user
/// is no shortcut, and another viewer's identity token presented on it is
/// judged by the same checks as anywhere else.
#[test]
fn an_instance_started_for_a_user_presents_its_viewers_identity_token() {
    let w = start("");
    create_integrations(&w);
    let dir = project(&w.hub, "hub-socket", "per-user");
    w.hub.cli("alice", Some(&dir), &["init"], None).ok();
    let file = dir.join("openseat.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    let text = if text.contains("[session]") {
        text.replace("[session]", "[session]\nidentity = \"start\"")
    } else {
        format!("{text}\n[session]\nidentity = \"start\"\n")
    };
    std::fs::write(&file, text).unwrap();
    let deployed = w.hub.cli("alice", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    grant_viewer(&w, "alice", "per-user", "bob");
    w.cli(
        "alice",
        &["integrations", "attach", "per-user", "gh", "--as", "viewer"],
        None,
    )
    .ok();
    let mut bob_hub = w.hub.browser_sign_in("bob", BOB_PASSWORD);
    let (_, bob_space) = w.hub.open_space("per-user", "/", &bob_hub);
    let seen = fixture(&w, "per-user", &bob_space, "/");
    let bob_socket = PathBuf::from(seen["socket"].as_str().unwrap());
    assert!(
        seen["identity"].as_str().is_some_and(|i| !i.is_empty()),
        "the instance is sent the identity token: {seen}"
    );
    // Without it, refused: the bound user is no shortcut.
    let without = fixture(&w, "per-user", &bob_space, "/token/gh?identity=0");
    assert_eq!(
        (without["status"].as_u64(), code_of(&without).as_str()),
        (Some(403), "integration.identity_invalid"),
        "{without}"
    );
    // With it, the checks of §5 run for bob: he connects and agrees, and
    // his instance gets his token.
    let answer = fixture(&w, "per-user", &bob_space, "/token/gh");
    assert_eq!(code_of(&answer), "integration.not_connected", "{answer}");
    let url = answer["body"]["url"].as_str().unwrap().to_owned();
    w.si.with(|s| {
        s.account = Account {
            id: "2002".into(),
            name: "octo-bob".into(),
        };
        s.granted = Some("repo read:user".into());
    });
    let consent = connect_then_consent(&w, &mut bob_hub, &url);
    let agreed = decide(&w, &bob_hub, &consent, "agree");
    assert_eq!(agreed.status, 303, "{}", agreed.text());
    let answer = fixture(&w, "per-user", &bob_space, "/token/gh");
    assert_eq!(answer["status"], 200, "{answer}");
    assert_eq!(answer["body"]["account"], "octo-bob", "{answer}");
    assert!(
        answer["body"]["access_token"]
            .as_str()
            .unwrap()
            .starts_with(TOKEN_PREFIX)
    );

    // Alice opens the space and gets an instance of her own. Her identity
    // token, presented on bob's instance's socket, is judged as it is on
    // hers: she has no connection, so neither socket gives a token, and
    // both say the same.
    let alice_hub = w.hub.browser_sign_in("alice", ALICE_PASSWORD);
    let (_, alice_space) = w.hub.open_space("per-user", "/", &alice_hub);
    let hers = fixture(&w, "per-user", &alice_space, "/");
    let alice_socket = PathBuf::from(hers["socket"].as_str().unwrap());
    assert_ne!(alice_socket, bob_socket, "one instance per user");
    let alice_identity = hers["identity"].as_str().unwrap().to_owned();
    if common::mechanism_only("the test speaks on a Hub socket as the space's user") {
        return;
    }
    let on_hers = on_socket(
        &alice_socket,
        "POST",
        "/v1/integrations/gh/token",
        &token_body(Some(&alice_identity)),
    );
    let on_bobs = on_socket(
        &bob_socket,
        "POST",
        "/v1/integrations/gh/token",
        &token_body(Some(&alice_identity)),
    );
    expect(&w, &on_hers, 409, Some("integration.not_connected"));
    expect(&w, &on_bobs, 409, Some("integration.not_connected"));
    // Bob's identity token on alice's instance gets bob's token, as the
    // checks of §5 allow: the token names the viewer, not the instance.
    let bob_identity = seen["identity"].as_str().unwrap().to_owned();
    let answer = on_socket(
        &alice_socket,
        "POST",
        "/v1/integrations/gh/token",
        &token_body(Some(&bob_identity)),
    );
    expect(&w, &answer, 200, None);
    assert_eq!(answer.1["account"], "octo-bob", "{}", answer.1);
}
