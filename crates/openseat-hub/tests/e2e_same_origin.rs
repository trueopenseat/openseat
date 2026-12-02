//! The development mode `content.mode = "same-origin"` for real: the
//! `openseat-hub` binary with the testing-only `process` backend, the
//! `openseat` CLI and the FastAPI fixture, served under `/s/<space>/` on
//! the Hub's own host.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.

mod common;

use common::{ADMIN_PASSWORD, Hub, Jar, http, project};

const ALICE_PASSWORD: &str = "alice has a long password";
const SPACE: &str = "api-fixture";

fn same_origin_hub() -> Hub {
    Hub::with_content("mode = \"same-origin\"\nallow_insecure_same_origin = true\n")
}

/// A request to the Hub's host, where in this mode the spaces are too.
fn get(hub: &Hub, path: &str, headers: &[(&str, &str)]) -> common::Reply {
    http(hub.port, "GET", &hub.hub_host(), path, headers, None)
}

#[test]
fn the_mode_is_refused_unless_the_operator_allows_it_in_so_many_words() {
    let hub = Hub::with_content("mode = \"same-origin\"\n");
    let check = hub.operator(&["check"]);
    assert_ne!(check.code, 0, "{}", check.all());
    assert!(
        check.all().contains("content.allow_insecure_same_origin"),
        "{}",
        check.all()
    );
    let serve = hub.operator(&["serve"]);
    assert_ne!(serve.code, 0, "{}", serve.all());
}

#[test]
fn a_fastapi_space_is_deployed_and_served_under_its_path_on_the_hub_s_host() {
    let mut hub = same_origin_hub();

    // --- the operator is told, loudly, before anything runs ---
    let check = hub.operator(&["check"]);
    assert_eq!(check.code, 0, "{}", check.all());
    let warning = check
        .stdout
        .lines()
        .find(|line| line.contains("same-origin"))
        .unwrap_or_else(|| panic!("no warning about the mode:\n{}", check.stdout));
    assert!(warning.starts_with("warning: "), "{warning}");
    assert!(warning.contains("NOT FOR PRODUCTION"), "{warning}");
    assert!(
        check
            .stdout
            .contains(&format!("spaces: {}/s/<space>/", hub.hub_origin())),
        "{}",
        check.stdout
    );

    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    assert!(
        hub.log().contains("NOT FOR PRODUCTION"),
        "the Hub did not warn at start:\n{}",
        hub.log()
    );
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let status = hub.cli("admin", None, &["admin", "status"], None).ok();
    assert!(
        status.stdout.contains("same-origin") && status.stdout.contains("NOT FOR PRODUCTION"),
        "{}",
        status.stdout
    );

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
    let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
    let otp = user["one_time_password"].as_str().unwrap();
    hub.login("alice", "alice", otp, Some(ALICE_PASSWORD), false)
        .ok();
    let alice = hub.token("alice");

    // --- deploy: the CLI prints the address under the Hub's host ---
    let dir = project(&hub, "fastapi", SPACE);
    hub.cli("alice", Some(&dir), &["init"], None).ok();
    let deployed = hub.cli("alice", Some(&dir), &["deploy"], None).ok();
    let base = format!("/s/{SPACE}");
    let url = format!("{}{base}/", hub.hub_origin());
    assert!(deployed.all().contains(&url), "{}", deployed.all());

    // --- an API client with a token ---
    let bearer = format!("Bearer {alice}");
    let root = get(&hub, &format!("{base}/"), &[("Authorization", &bearer)]);
    assert_eq!(root.status, 200, "{}", root.text());
    assert_eq!(root.json()["fixture"], "fastapi");
    assert_eq!(root.json()["version"], "1");

    // The application is asked for the path inside the space and is told
    // the prefix; no credential of the Hub reaches it.
    let echoed = get(
        &hub,
        &format!("{base}/headers"),
        &[
            ("Authorization", &bearer),
            ("Cookie", "openseat_session=stolen; theme=dark"),
            ("X-Forwarded-Prefix", "/forged"),
        ],
    );
    assert_eq!(echoed.status, 200, "{}", echoed.text());
    let seen = echoed.text();
    assert!(
        seen.contains(&format!("[\"x-forwarded-prefix\",\"{base}\"]")),
        "{seen}"
    );
    assert!(!seen.contains("/forged"), "{seen}");
    assert!(!seen.contains("stolen"), "{seen}");
    assert!(!seen.contains(&alice), "the token reached the application");
    assert!(seen.contains("theme=dark"), "{seen}");

    // uvicorn was started with the prefix as its root path, so what
    // FastAPI generates points inside the space.
    let docs = get(&hub, &format!("{base}/docs"), &[("Authorization", &bearer)]);
    assert_eq!(docs.status, 200, "{}", docs.text());
    assert!(
        docs.text().contains(&format!("{base}/openapi.json")),
        "the generated page does not know its prefix:\n{}",
        docs.text()
    );
    let openapi = get(
        &hub,
        &format!("{base}/openapi.json"),
        &[("Authorization", &bearer)],
    );
    assert_eq!(openapi.status, 200, "{}", openapi.text());
    assert_eq!(openapi.json()["servers"][0]["url"], base.as_str());

    // --- what is not a space's ---
    let bare = get(&hub, &base, &[("Authorization", &bearer)]);
    assert_eq!(bare.status, 308);
    assert_eq!(bare.header("location"), Some(format!("{base}/").as_str()));
    assert_eq!(get(&hub, "/s/nobody/", &[]).status, 404);
    // Without a credential a private space answers nothing.
    let anonymous = get(&hub, &format!("{base}/"), &[]);
    assert_eq!(anonymous.status, 401, "{}", anonymous.text());
    // The Hub's own paths are still the Hub's.
    assert_eq!(get(&hub, "/api/v1/meta", &[]).status, 200);
    assert_eq!(
        get(&hub, "/api/v1/meta", &[]).json()["content_mode"],
        "same-origin"
    );
    // A space's host name means nothing in this mode.
    let by_host = http(
        hub.port,
        "GET",
        &hub.space_host(SPACE),
        "/",
        &[("Authorization", &bearer)],
        None,
    );
    assert_eq!(by_host.status, 421, "{}", by_host.text());

    // --- a browser: sign-in on the same host, and back to the page ---
    let hub_jar = hub.browser_sign_in("alice", ALICE_PASSWORD);
    let html = ("Accept", "text/html");
    let asked = format!("{base}/?from=test");
    let first = get(&hub, &asked, &[html]);
    assert_eq!(first.status, 302, "{}", first.text());
    let mut jar = Jar::default();
    jar.take(&first);
    let state = first
        .headers
        .iter()
        .find(|(n, v)| n.eq_ignore_ascii_case("set-cookie") && v.starts_with("openseat_state="))
        .map(|(_, v)| v.clone())
        .expect("a state cookie");
    assert!(state.contains(&format!("Path={base}/")), "{state}");
    let to_hub = first.header("location").unwrap().to_owned();
    let authorize = to_hub
        .strip_prefix(&hub.hub_origin())
        .unwrap_or_else(|| panic!("the redirect leaves the Hub: {to_hub}"));
    assert!(authorize.starts_with("/auth/authorize?"), "{authorize}");
    let hub_cookie = hub_jar.header();
    let second = get(&hub, authorize, &[html, ("Cookie", &hub_cookie)]);
    assert_eq!(second.status, 302, "{}", second.text());
    let back = second.header("location").unwrap().to_owned();
    let callback = back
        .strip_prefix(&hub.hub_origin())
        .unwrap_or_else(|| panic!("the way back leaves the Hub's host: {back}"));
    assert!(
        callback.starts_with(&format!("{base}/.openseat/callback?")),
        "{callback}"
    );
    let cookie = jar.header();
    let third = get(&hub, callback, &[html, ("Cookie", &cookie)]);
    assert_eq!(third.status, 302, "{}", third.text());
    assert_eq!(third.header("location"), Some(asked.as_str()));
    let session = third
        .headers
        .iter()
        .find(|(n, v)| n.eq_ignore_ascii_case("set-cookie") && v.starts_with("openseat_content="))
        .map(|(_, v)| v.clone())
        .expect("a content-session cookie");
    assert!(session.contains(&format!("Path={base}/")), "{session}");
    jar.take(&third);
    assert!(jar.has("openseat_content") && !jar.has("openseat_state"));
    let cookie = jar.header();
    let page = get(&hub, &asked, &[html, ("Cookie", &cookie)]);
    assert_eq!(page.status, 200, "{}", page.text());
    assert_eq!(page.json()["fixture"], "fastapi");

    // A code is for one space and one browser: replaying the callback
    // gives no second session.
    // The refusal is a redirect to a page without the code in its
    // address.
    let replay = get(&hub, callback, &[html, ("Cookie", &cookie)]);
    assert_eq!(replay.status, 302, "{}", replay.text());
    let refused = format!("{base}/.openseat/refused");
    assert_eq!(replay.header("location"), Some(refused.as_str()));
    assert!(
        !replay
            .headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("set-cookie")
                && v.starts_with("openseat_content=")
                && !v.starts_with("openseat_content=;")),
        "no second session"
    );
    assert_eq!(get(&hub, &refused, &[html]).status, 403);
}
