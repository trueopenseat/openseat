//! Acceptance test G-5 in a real browser: the content-session flow from
//! a private space to the Hub's sign-in page and back, a Shiny session
//! over its WebSocket, and the browser's refusal to let a page of one
//! space read another space or the Hub.
//!
//! Needs what the other end-to-end tests need (uv, Python, the package
//! index), and Node with Playwright and its Chromium. Without those two
//! the tests fail; `OPENSEAT_SKIP_BROWSER_TESTS=1` skips them and says so.

mod common;

use common::{ADMIN_PASSWORD, CONTENT_DOMAIN, HUB_HOST, Hub, project};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

const SKIP: &str = "OPENSEAT_SKIP_BROWSER_TESTS";
const ALICE_PASSWORD: &str = "alice has a long password";
const API: &str = "api-a";
const SHINY: &str = "shiny-b";
const STREAMLIT: &str = "streamlit-c";

/// Whether the browser tests were switched off. Said aloud, so that a
/// run without them cannot be mistaken for a run with them.
fn skipped() -> bool {
    let skip = std::env::var(SKIP).is_ok_and(|v| v == "1");
    if skip {
        eprintln!("SKIPPED: {SKIP}=1, so nothing was checked in a browser.");
    }
    skip
}

/// Fails, naming the way out, unless Node can load Playwright.
fn require_playwright() {
    let how = format!(
        "The browser tests need Node with the `playwright` package and its Chromium. \
         Install them, or set {SKIP}=1 to skip these tests."
    );
    let probe = Command::new("node")
        .args(["-e", "require('playwright').chromium.executablePath()"])
        .output()
        .unwrap_or_else(|e| panic!("`node` could not be run ({e}). {how}"));
    assert!(
        probe.status.success(),
        "Node cannot load Playwright:\n{}\n{how}",
        String::from_utf8_lossy(&probe.stderr)
    );
}

/// Runs the driver script and returns what it observed.
fn drive(hub: &Hub, input: &Value) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/browser/g5.cjs");
    let output = Command::new("node")
        .arg(script)
        .env("OPENSEAT_BROWSER_TEST", input.to_string())
        .output()
        .expect("node runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let seen: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "the browser script printed no result ({e}):\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert!(
        output.status.success() && seen["ok"] == true,
        "the browser script failed after {}:\n{}\nthe pages then: {:#}\nthe browser's console: {:#}\nthe Hub's log:\n{}",
        seen["steps"],
        seen["error"].as_str().unwrap_or(""),
        seen["pages"],
        seen["console_errors"],
        hub.log()
    );
    seen
}

/// A started Hub with the publisher `alice`.
fn hub_with_alice(mut hub: Hub) -> Hub {
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let made = hub
        .cli(
            "admin",
            None,
            &[
                "--json",
                "admin",
                "users",
                "create",
                "alice",
                "--role",
                "publisher",
            ],
            None,
        )
        .ok();
    let user: Value = serde_json::from_str(&made.stdout).unwrap();
    let otp = user["one_time_password"].as_str().unwrap();
    hub.login("alice", "alice", otp, Some(ALICE_PASSWORD), false)
        .ok();
    hub
}

fn deploy(hub: &Hub, fixture: &str, space: &str) {
    let dir = project(hub, fixture, space);
    hub.cli("alice", Some(&dir), &["init"], None).ok();
    hub.cli("alice", Some(&dir), &["deploy"], None).ok();
}

/// What the Shiny part of the script must have seen, in either mode.
fn assert_flow(seen: &Value, hub: &Hub, shiny: &str, websocket: &str) {
    let sign_in = seen["sign_in_url"].as_str().unwrap();
    assert!(
        sign_in.starts_with(&format!("{}/auth/signin", hub.hub_origin())),
        "a browser without a session was not sent to the Hub's sign-in page: {sign_in}"
    );
    assert_eq!(seen["sign_in_has_form"], true, "{seen}");
    assert_eq!(seen["content_before_sign_in"], false, "{seen}");
    let after_wrong = seen["after_wrong_password_url"].as_str().unwrap();
    assert!(
        after_wrong.starts_with(&hub.hub_origin()) && !after_wrong.starts_with(shiny),
        "a wrong password left the Hub's page: {after_wrong}"
    );
    // Back on the page that was asked for, query included.
    assert_eq!(seen["landed_url"], format!("{shiny}?from=browser"));
    assert_eq!(seen["first_answer"], "computed:42");
    assert_eq!(seen["second_answer"], "computed:21");
    let sockets = seen["websockets"].as_array().unwrap();
    assert!(!sockets.is_empty(), "no WebSocket was opened: {seen}");
    let socket = &sockets[0];
    assert!(
        socket["url"].as_str().unwrap().starts_with(websocket),
        "{socket}"
    );
    assert!(socket["received"].as_u64().unwrap() >= 2, "{socket}");
    assert!(socket["sent"].as_u64().unwrap() >= 2, "{socket}");
    // No script of the application can read a cookie of the Hub's.
    let cookies = seen["cookies"].as_array().unwrap();
    for name in ["openseat_session", "openseat_content", "openseat_route"] {
        let cookie = cookies
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("the browser holds no {name} cookie: {cookies:?}"));
        assert_eq!(cookie["httpOnly"], true, "{cookie}");
    }
    assert_eq!(seen["script_visible_cookies"], "", "{seen}");
}

#[test]
fn a_browser_signs_in_to_a_private_space_and_cannot_read_across_origins() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = hub_with_alice(Hub::new());
    deploy(&hub, "fastapi", API);
    deploy(&hub, "shiny-python", SHINY);

    let api = format!("http://{}/", hub.space_host(API));
    let shiny = format!("http://{}/", hub.space_host(SHINY));
    let seen = drive(
        &hub,
        &json!({
            "mode": "subdomain",
            "hub": hub.hub_origin(),
            "api": api,
            "shiny": shiny,
            "user": "alice",
            "password": ALICE_PASSWORD,
            "hosts": [format!("*.{CONTENT_DOMAIN}")],
        }),
    );
    eprintln!("browser: Chromium {}", seen["browser"]);

    assert_flow(
        &seen,
        &hub,
        &shiny,
        &format!("ws://{}/websocket", hub.space_host(SHINY)),
    );
    // Each cookie is on its own host: the sign-in on the Hub's, the
    // content session on the space's.
    let cookies = seen["cookies"].as_array().unwrap();
    let host_of = |name: &str| -> Vec<&str> {
        cookies
            .iter()
            .filter(|c| c["name"] == name)
            .map(|c| c["domain"].as_str().unwrap())
            .collect()
    };
    assert_eq!(host_of("openseat_session"), [HUB_HOST]);
    assert_eq!(
        host_of("openseat_content"),
        [format!("{SHINY}.{CONTENT_DOMAIN}")]
    );

    // The second space opened with the same sign-in, without a form.
    assert_eq!(seen["api_page_url"], api);
    assert!(
        seen["api_page_text"]
            .as_str()
            .unwrap()
            .contains("\"fixture\":\"fastapi\""),
        "{seen}"
    );

    // The control: the page reads its own space. If this were false, the
    // refusals below would prove nothing.
    let reads = &seen["reads"];
    eprintln!("what each attempt to read across origins got: {reads:#}");
    assert_eq!(reads["own_space"]["read"], true, "{reads}");
    assert_eq!(reads["own_space"]["got"], true, "{reads}");
    for attempt in [
        "fetch_other_space",
        "fetch_other_space_no_cors",
        "xhr_other_space",
        "frame_other_space",
        "fetch_hub_api",
        "fetch_hub_page",
        "frame_hub_page",
        "websocket_other_space",
        "post_hub_sign_out",
    ] {
        assert_eq!(
            reads[attempt]["read"], false,
            "a page of one space got through with `{attempt}`: {}",
            reads[attempt]
        );
    }
    // The frames were refused by the browser's origin rule itself.
    for attempt in ["frame_other_space", "frame_hub_page"] {
        let error = reads[attempt]["error"].as_str().unwrap();
        assert!(error.starts_with("SecurityError"), "{attempt}: {error}");
    }
    // The cross-site sign-out did not happen: the Hub still knows alice.
    let hub_page = seen["hub_page_after_cross_site_post"].as_str().unwrap();
    assert!(
        hub_page.contains("You are signed in as alice"),
        "{hub_page}"
    );
}

#[test]
fn in_same_origin_mode_a_browser_signs_in_and_shiny_works_under_its_path() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = hub_with_alice(Hub::with_content(
        "mode = \"same-origin\"\nallow_insecure_same_origin = true\n",
    ));
    deploy(&hub, "shiny-python", SHINY);
    deploy(&hub, "streamlit", STREAMLIT);
    let shiny = format!("{}/s/{SHINY}/", hub.hub_origin());
    let streamlit = format!("{}/s/{STREAMLIT}/", hub.hub_origin());
    let seen = drive(
        &hub,
        &json!({
            "mode": "same-origin",
            "hub": hub.hub_origin(),
            "shiny": shiny,
            "streamlit": streamlit,
            "user": "alice",
            "password": ALICE_PASSWORD,
            "hosts": [],
        }),
    );
    assert_flow(
        &seen,
        &hub,
        &shiny,
        &format!("ws://{}/s/{SHINY}/websocket", hub.hub_host()),
    );
    // The space's cookies are limited to its path.
    let cookies = seen["cookies"].as_array().unwrap();
    let content = cookies
        .iter()
        .find(|c| c["name"] == "openseat_content")
        .unwrap();
    assert_eq!(content["path"], format!("/s/{SHINY}/"), "{content}");
    // Streamlit's page finds its scripts and its WebSocket under the
    // prefix without being told the prefix.
    assert_eq!(seen["streamlit_url"], streamlit);
    let sockets = seen["streamlit_websockets"].as_array().unwrap();
    let wanted = format!("ws://{}/s/{STREAMLIT}/_stcore/stream", hub.hub_host());
    assert!(
        sockets.iter().any(|url| url.as_str() == Some(&wanted)),
        "{sockets:?}"
    );
}
