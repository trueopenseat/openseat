//! Acceptance test G-5 in a real browser: the content-session flow from
//! a private space to the Hub's sign-in page and back, a Shiny session
//! over its WebSocket, and the browser's refusal to let a page of one
//! space read another space or the Hub.
//!
//! Needs what the other end-to-end tests need (uv, Python, the package
//! index), and Node with Playwright and its Chromium (or the browser
//! `OPENSEAT_TEST_BROWSER` names: `firefox`; WebKit cannot map the names of
//! the subdomain test). Without those two
//! the tests fail; `OPENSEAT_SKIP_BROWSER_TESTS=1` skips them and says so.

#[path = "common/browser.rs"]
mod browser;
mod common;

use browser::{require_playwright, skipped};
use common::{ADMIN_PASSWORD, CONTENT_DOMAIN, HUB_HOST, Hub, project};
use serde_json::{Value, json};

const ALICE_PASSWORD: &str = "alice has a long password";
const API: &str = "api-a";
const SHINY: &str = "shiny-b";
const STREAMLIT: &str = "streamlit-c";

/// Runs the driver script and returns what it observed.
fn drive(hub: &Hub, input: &Value) -> Value {
    browser::drive("g5.cjs", input, || hub.log())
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
    // The spaces are subdomains of a name that resolves to this machine.
    if browser::skipped_without_names("the subdomain test") {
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
            // Each name on its own: Firefox maps no wildcard.
            "hosts": [format!("{API}.{CONTENT_DOMAIN}"), format!("{SHINY}.{CONTENT_DOMAIN}")],
        }),
    );
    eprintln!("browser: {} {}", seen["browser_name"], seen["browser"]);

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
