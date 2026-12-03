//! `content.mode = "host"` for real (acceptance gate G-6, and the `host`
//! half of G-7): the `openseat-hub` binary with the testing-only `process`
//! backend, the `openseat` CLI, and the FastAPI and Shiny fixtures served
//! under `/s/<space>/` of one content host.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`. The
//! document test also needs `OPENSEAT_TEST_QUARTO`; without it that test
//! prints a line that says so and checks nothing.

mod common;

use common::{ADMIN_PASSWORD, Hub, Jar, Reply, http, project};
use std::path::{Path, PathBuf};
use std::process::Command;

const CONTENT_HOST: &str = "content.test";
const ALICE_PASSWORD: &str = "alice has a long password";
const BOB_PASSWORD: &str = "bob has a long password too";
const API: &str = "api-fixture";
const KIT: &str = "kit";
const SHINY: &str = "shiny-fixture";

fn host_hub() -> Hub {
    Hub::with_content(&format!("mode = \"host\"\nhost = \"{CONTENT_HOST}\"\n"))
}

fn content_host(hub: &Hub) -> String {
    format!("{CONTENT_HOST}:{}", hub.port)
}

fn content_origin(hub: &Hub) -> String {
    format!("http://{}", content_host(hub))
}

/// A request to the content host.
fn get(hub: &Hub, path: &str, headers: &[(&str, &str)]) -> Reply {
    http(hub.port, "GET", &content_host(hub), path, headers, None)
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

/// Starts the Hub and signs in the administrator and the publisher Alice.
fn started(mut hub: Hub) -> Hub {
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    add_user(&hub, "alice", "publisher", ALICE_PASSWORD);
    hub
}

fn deploy(hub: &Hub, fixture: &str, space: &str) -> PathBuf {
    let dir = project(hub, fixture, space);
    hub.cli("alice", Some(&dir), &["init"], None).ok();
    let deployed = hub.cli("alice", Some(&dir), &["deploy"], None).ok();
    let url = format!("{}/s/{space}/", content_origin(hub));
    assert!(deployed.all().contains(&url), "{}", deployed.all());
    dir
}

/// The `Set-Cookie` lines of an answer that are the application's.
fn application_cookies(reply: &Reply) -> Vec<String> {
    reply
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.clone())
        .filter(|v| !v.contains("openseat_"))
        .collect()
}

#[test]
fn the_operator_is_warned_at_check_at_start_and_in_admin_status() {
    let hub = host_hub();
    let check = hub.operator(&["check"]);
    assert_eq!(check.code, 0, "{}", check.all());
    let warning = check
        .stdout
        .lines()
        .find(|line| line.contains("content.mode is \"host\""))
        .unwrap_or_else(|| panic!("no warning about the mode:\n{}", check.stdout));
    assert!(warning.starts_with("warning: "), "{warning}");
    assert!(
        warning.contains("NOT protected from each other"),
        "{warning}"
    );
    assert!(
        check
            .stdout
            .contains(&format!("spaces: {}/s/<space>/", content_origin(&hub))),
        "{}",
        check.stdout
    );

    let hub = started(hub);
    assert!(
        hub.log().contains("NOT protected from each other"),
        "the Hub did not warn at start:\n{}",
        hub.log()
    );
    let status = hub.cli("admin", None, &["admin", "status"], None).ok();
    assert!(
        status.stdout.contains("content:  host")
            && status.stdout.contains("NOT protected from each other"),
        "{}",
        status.stdout
    );
    let meta = hub.api("GET", "/api/v1/meta", None, None).json();
    assert_eq!(meta["content_mode"], "host");
    assert_eq!(meta["content_host"], CONTENT_HOST);
}

#[test]
fn a_host_that_is_the_hub_s_own_is_refused_as_the_content_host() {
    let hub = Hub::with_content("mode = \"host\"\nhost = \"localhost\"\n");
    let check = hub.operator(&["check"]);
    assert_ne!(check.code, 0, "{}", check.all());
    assert!(check.all().contains("content.host"), "{}", check.all());
    let hub = Hub::with_content("mode = \"host\"\n");
    let check = hub.operator(&["check"]);
    assert_ne!(check.code, 0, "{}", check.all());
    assert!(check.all().contains("content.host"), "{}", check.all());
}

#[test]
fn applications_are_served_under_their_prefix_on_the_one_content_host() {
    let hub = started(host_hub());
    let alice = hub.token("alice");
    let bearer = format!("Bearer {alice}");
    let auth = [("Authorization", bearer.as_str())];

    // --- G-6: FastAPI under /s/<space>/ with its marker ---
    deploy(&hub, "fastapi", API);
    let base = format!("/s/{API}");
    let root = get(&hub, &format!("{base}/"), &auth);
    assert_eq!(root.status, 200, "{}", root.text());
    assert_eq!(root.json()["fixture"], "fastapi");
    // The application is asked for the path inside the space and is told
    // the prefix; a prefix a client claims is not believed.
    let echoed = get(
        &hub,
        &format!("{base}/headers"),
        &[
            ("Authorization", &bearer),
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
    assert!(!seen.contains(&alice), "the token reached the application");
    let openapi = get(&hub, &format!("{base}/openapi.json"), &auth);
    assert_eq!(openapi.json()["servers"][0]["url"], base.as_str());

    // --- G-6: /s/<space> redirects to /s/<space>/ ---
    let bare = get(&hub, &base, &auth);
    assert_eq!(bare.status, 308);
    assert_eq!(bare.header("location"), Some(format!("{base}/").as_str()));

    // --- what is not a space's ---
    assert_eq!(get(&hub, "/s/nobody/", &auth).status, 404);
    assert_eq!(get(&hub, "/", &auth).status, 404);
    // The Hub's API is not on the content host, and no space is on the
    // Hub's.
    let api_here = get(&hub, "/api/v1/meta", &[]);
    assert_eq!(api_here.status, 404, "{}", api_here.text());
    let space_there = http(
        hub.port,
        "GET",
        &hub.hub_host(),
        &format!("{base}/"),
        &auth,
        None,
    );
    assert_eq!(space_there.status, 404, "{}", space_there.text());
    assert!(!space_there.text().contains("fastapi"));
    // No host name stands for a space in this mode.
    let by_name = http(
        hub.port,
        "GET",
        &format!("{API}.{CONTENT_HOST}:{}", hub.port),
        "/",
        &auth,
        None,
    );
    assert_eq!(by_name.status, 421, "{}", by_name.text());
    // Without a credential a private space answers nothing.
    assert_eq!(get(&hub, &format!("{base}/"), &[]).status, 401);

    // --- a path is normalised before it names a space ---
    for path in [
        format!("{base}/%2e%2e/{KIT}/"),
        format!("{base}/..%2f{KIT}/"),
        format!("{base}/x%2Fy"),
        format!("{base}/a%5cb"),
        "/s/%2e%2e/api/v1/meta".to_owned(),
    ] {
        let reply = get(&hub, &path, &auth);
        assert_eq!(reply.status, 400, "{path}: {}", reply.text());
    }

    // --- G-6: an application's cookies stay beneath its prefix ---
    deploy(&hub, "per-user", KIT);
    let kit = format!("/s/{KIT}");
    let reply = get(&hub, &format!("{kit}/cookie"), &auth);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["base_path"], kit.as_str());
    assert_eq!(
        reply.json()["url"],
        format!("{}{kit}/", content_origin(&hub)).as_str()
    );
    let cookies = application_cookies(&reply);
    assert_eq!(cookies.len(), 2, "{:?}", reply.headers);
    for cookie in &cookies {
        let lower = cookie.to_ascii_lowercase();
        assert!(lower.contains(&format!("path={kit}/")), "{cookie}");
        assert!(!lower.contains("domain"), "{cookie}");
    }
    assert_eq!(reply.header("service-worker-allowed"), None);
    // A redirect by a path of the application's own leads into the space.
    let gone = get(&hub, &format!("{kit}/go"), &auth);
    assert_eq!(gone.status, 302);
    assert_eq!(
        gone.header("location"),
        Some(format!("{kit}/landing").as_str())
    );

    // --- G-6: nothing under /s/<space>/.openseat/ reaches the application ---
    for path in [
        format!("{kit}/.openseat/"),
        format!("{kit}/.openseat/anything"),
        format!("{kit}/.openseat/callback"),
    ] {
        let reply = get(&hub, &path, &auth);
        // The Hub answers: nothing is here.
        assert_eq!(reply.status, 404, "{path}: {}", reply.text());
        assert!(
            !reply.text().contains("\"detail\""),
            "{path} was answered by the application: {}",
            reply.text()
        );
    }

    // --- a browser: one content session for the host ---
    let hub_jar = hub.browser_sign_in("alice", ALICE_PASSWORD);

    // --- G-6: the Hub refuses a state-changing request from the content
    //     host's origin, whatever the browser attached to it ---
    let origin = content_origin(&hub);
    let hub_cookie = hub_jar.header();
    for (path, kind, body) in [
        (
            "/auth/signout",
            "application/x-www-form-urlencoded",
            "return=%2F",
        ),
        (
            "/auth/signin",
            "application/x-www-form-urlencoded",
            "username=alice&password=x&return=%2F",
        ),
        (
            "/api/v1/spaces",
            "application/json",
            "{\"name\":\"made-by-content\",\"type\":\"fastapi\"}",
        ),
    ] {
        let forged = http(
            hub.port,
            "POST",
            &hub.hub_host(),
            path,
            &[
                ("Cookie", &hub_cookie),
                ("Content-Type", kind),
                ("Origin", &origin),
            ],
            Some(body.as_bytes()),
        );
        assert_eq!(forged.status, 403, "{path}: {}", forged.text());
        assert!(
            forged.text().contains("auth.origin_refused"),
            "{path}: {}",
            forged.text()
        );
    }
    // The session the forged sign-out named is still good.
    let still = http(
        hub.port,
        "GET",
        &hub.hub_host(),
        "/",
        &[("Accept", "text/html"), ("Cookie", &hub_cookie)],
        None,
    );
    assert!(still.status < 400, "{}", still.text());
    let made = hub
        .api("GET", "/api/v1/spaces/made-by-content", Some(&alice), None)
        .status;
    assert_eq!(made, 404, "the forged request made a space");

    let mut jar = Jar::default();
    let asked = format!("{kit}/?from=test");
    let first = get(&hub, &asked, &[("Accept", "text/html")]);
    assert_eq!(first.status, 302, "{}", first.text());
    // The flow ends with a form the Hub's page posts; no state cookie
    // is part of it on the content host.
    assert!(first.set_cookies().is_empty(), "{:?}", first.headers);
    let page = hub.open_at(&content_host(&hub), &asked, &hub_jar, &mut jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert_eq!(page.json()["fixture"], "per-user");
    assert!(jar.has("openseat_content") && !jar.has("openseat_state"));
    // The same session opens Alice's other space without a second flow.
    let cookie = jar.header();
    let other = get(
        &hub,
        &format!("{base}/"),
        &[("Accept", "text/html"), ("Cookie", &cookie)],
    );
    assert_eq!(other.status, 200, "{}", other.text());
    assert_eq!(other.json()["fixture"], "fastapi");
    // It opens nothing its user may not open: Bob has a session on the
    // host too, and Alice's spaces stay closed to him.
    add_user(&hub, "bob", "viewer", BOB_PASSWORD);
    let bob_hub_jar = hub.browser_sign_in("bob", BOB_PASSWORD);
    let mut bob_jar = Jar::default();
    let denied = hub.open_at(&content_host(&hub), &asked, &bob_hub_jar, &mut bob_jar);
    assert_eq!(denied.status, 403, "{}", denied.text());
    assert!(!denied.text().contains("per-user"));

    // --- G-7 in this mode: an alias is the path /<alias>/ ---
    hub.cli("alice", None, &["addresses", "add", KIT, "shop"], None)
        .ok();
    let by_alias = get(&hub, "/shop/", &auth);
    assert_eq!(by_alias.status, 200, "{}", by_alias.text());
    assert_eq!(by_alias.json()["fixture"], "per-user");
    assert_eq!(get(&hub, "/shop", &auth).status, 308);
    let cookies = application_cookies(&get(&hub, "/shop/cookie", &auth));
    assert_eq!(cookies.len(), 2);
    for cookie in &cookies {
        assert!(
            cookie.to_ascii_lowercase().contains("path=/shop/"),
            "{cookie}"
        );
    }
    // Each address has one path: an alias is not under /s/, and a name is
    // not at the root.
    assert_eq!(get(&hub, "/s/shop/", &auth).status, 404);
    assert_eq!(get(&hub, &format!("/{KIT}/"), &auth).status, 404);
    // `s` is reserved, and so is every other reserved name.
    for reserved in ["s", "api", "www"] {
        let refused = hub.cli("alice", None, &["addresses", "add", KIT, reserved], None);
        assert_ne!(refused.code, 0);
        assert!(
            refused.all().contains("conflict.address_taken"),
            "{}",
            refused.all()
        );
    }
    let listed = hub
        .cli("alice", None, &["addresses", "list", KIT], None)
        .ok();
    assert!(
        listed
            .stdout
            .contains(&format!("{}/shop/", content_origin(&hub))),
        "{}",
        listed.stdout
    );
    hub.cli("alice", None, &["addresses", "remove", KIT, "shop"], None)
        .ok();
    assert_eq!(get(&hub, "/shop/", &auth).status, 404);

    // --- G-6: Shiny for Python with a working WebSocket ---
    deploy(&hub, "shiny-python", SHINY);
    let shiny = format!("/s/{SHINY}");
    let cookie = jar.header();
    let page = get(
        &hub,
        &format!("{shiny}/"),
        &[("Accept", "text/html"), ("Cookie", &cookie)],
    );
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("shiny"), "{}", page.text());
    // The routing cookie is the space's own, with the path of its address.
    let route = page
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.clone())
        .find(|c| c.starts_with("openseat_route_"))
        .unwrap_or_else(|| panic!("no routing cookie: {:?}", page.headers));
    assert!(route.contains(&format!("Path={shiny}/")), "{route}");
    jar.take(&page);
    assert_eq!(
        common::computed_by_shiny_at(&hub, &content_host(&hub), &shiny, &jar, 6),
        "computed:42"
    );
}

/// The review's attack on `host` mode: a publisher starts a flow on a
/// machine of their own and has the viewer's browser carry its `state` to
/// the Hub, to get hold of the code the Hub issues for the viewer and
/// redeem it elsewhere for the viewer's session, which is good on the
/// whole content host.
#[test]
fn a_publisher_cannot_get_a_viewer_s_code_or_use_one_outside_the_viewer_s_browser() {
    let hub = started(host_hub());
    deploy(&hub, "per-user", KIT);
    add_user(&hub, "bob", "viewer", BOB_PASSWORD);
    hub.cli(
        "alice",
        None,
        &[
            "access", "grant", "--user", "bob", "--role", "viewer", "--space", KIT,
        ],
        None,
    )
    .ok();
    let kit = format!("/s/{KIT}");
    let content = content_host(&hub);

    // 1. The attacker, on their own machine: a flow of their own.
    let begun = get(&hub, &format!("{kit}/"), &[("Accept", "text/html")]);
    assert_eq!(begun.status, 302);
    let to_hub = begun.header("location").unwrap().to_owned();
    let authorize = to_hub.strip_prefix(&hub.hub_origin()).unwrap().to_owned();

    // 2. The viewer's browser is sent to that address of the Hub. Bob is
    //    signed in and may open the space, so the Hub issues a code.
    let bob_hub = hub.browser_sign_in("bob", BOB_PASSWORD);
    let bob_cookie = bob_hub.header();
    let answer = http(
        hub.port,
        "GET",
        &hub.hub_host(),
        &authorize,
        &[("Accept", "text/html"), ("Cookie", &bob_cookie)],
        None,
    );
    // The code is in no address: the Hub answers with a page of its own,
    // not with a redirect to the content host. Before the fix the code
    // was in `Location`, at an address under the attacker's space.
    assert_eq!(answer.status, 200, "{}", answer.text());
    assert!(answer.header("location").is_none(), "{:?}", answer.headers);
    let form = common::posted_form(&answer.text()).expect("the Hub's form");
    assert_eq!(form.action, format!("http://{content}/.openseat/callback"));
    assert!(!form.action.contains(&form.code));
    // No other origin can read that page, frame it, or keep a handle on
    // its window, and it tells the content host its origin and no more.
    assert_eq!(answer.header("x-frame-options"), Some("DENY"));
    assert_eq!(
        answer.header("cross-origin-opener-policy"),
        Some("same-origin")
    );
    assert_eq!(
        answer.header("cross-origin-resource-policy"),
        Some("same-origin")
    );
    assert_eq!(answer.header("referrer-policy"), Some("strict-origin"));
    let policy = answer.header("content-security-policy").unwrap();
    assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
    assert!(policy.contains("default-src 'none'"), "{policy}");
    assert!(answer.header("access-control-allow-origin").is_none());
    assert!(!answer.text().contains("<script"));

    // 3. Suppose the attacker had the code all the same. The address of
    //    their space has no callback, so nothing shows it there.
    let old_way = get(
        &hub,
        &format!(
            "{kit}/.openseat/callback?code={}&state={}",
            form.code, form.state
        ),
        &[("Accept", "text/html")],
    );
    assert_eq!(old_way.status, 404, "{}", old_way.text());
    assert!(old_way.set_cookies().is_empty());
    //    A form sent by a page of theirs, in any browser, states that
    //    page's origin: it is not taken, and the code is used up.
    let body = format!("code={}&state={}", form.code, form.state);
    let post = |origin: &str| {
        http(
            hub.port,
            "POST",
            &content,
            "/.openseat/callback",
            &[
                ("Accept", "text/html"),
                ("Origin", origin),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            Some(body.as_bytes()),
        )
    };
    let from_space = post(&content_origin(&hub));
    assert_eq!(from_space.status, 303, "{}", from_space.text());
    assert_eq!(from_space.header("location"), Some("/.openseat/refused"));
    assert!(
        from_space.set_cookies().is_empty(),
        "{:?}",
        from_space.headers
    );
    //    Now even the Hub's own page could not redeem it.
    let spent = post(&hub.hub_origin());
    assert_eq!(spent.status, 303);
    assert_eq!(spent.header("location"), Some("/.openseat/refused"));
    assert!(spent.set_cookies().is_empty());
    let told = get(&hub, "/.openseat/refused", &[("Accept", "text/html")]);
    assert_eq!(told.status, 403);
    assert!(told.text().contains("did not complete"), "{}", told.text());

    // 4. The viewer's own flow is not disturbed: their browser gets the
    //    session, in a cookie no script reads.
    let mut bob_jar = Jar::default();
    let page = hub.open_at(&content, &format!("{kit}/"), &bob_hub, &mut bob_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert_eq!(page.json()["fixture"], "per-user");
    assert!(bob_jar.has("openseat_content"));
}

// ------------------------------------------------------------ documents

fn quarto() -> Option<(PathBuf, String)> {
    let Some(program) = std::env::var_os("OPENSEAT_TEST_QUARTO").map(PathBuf::from) else {
        eprintln!(
            "SKIPPED: the document test in `host` mode did not run: OPENSEAT_TEST_QUARTO is \
             not set. Set it to the path of the `quarto` program."
        );
        return None;
    };
    let output = Command::new(&program)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("{} does not run: {e}", program.display()));
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert!(!version.is_empty());
    Some((program, version))
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The relative addresses of the files a page loads.
fn loaded_files(html: &str) -> Vec<String> {
    let mut found = Vec::new();
    for attribute in ["src=\"", "href=\""] {
        let mut rest = html;
        while let Some(at) = rest.find(attribute) {
            rest = &rest[at + attribute.len()..];
            let Some(end) = rest.find('"') else { break };
            let value = &rest[..end];
            let relative = !value.is_empty()
                && !value.starts_with('#')
                && !value.starts_with('/')
                && !value.contains(':');
            if relative && !found.iter().any(|f| f == value) {
                found.push(value.to_owned());
            }
        }
    }
    found
}

#[test]
fn a_document_s_output_loads_its_files_under_the_prefix() {
    let Some((program, version)) = quarto() else {
        return;
    };
    let hub = host_hub();
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str(&format!(
        "\n[[tools.installed]]\nname = \"quarto\"\nversion = \"{version}\"\npath = \"{}\"\n",
        program.parent().unwrap().display()
    ));
    std::fs::write(hub.config_path(), config).unwrap();
    let hub = started(hub);
    let space = "report";
    let dir = hub.dir.path().join("projects").join(space);
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/quarto-markdown"),
        &dir,
    );
    hub.cli("alice", Some(&dir), &["init"], None).ok();
    let deployed = hub.cli("alice", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());

    let bearer = format!("Bearer {}", hub.token("alice"));
    let auth = [("Authorization", bearer.as_str())];
    let base = format!("/s/{space}");
    let page = get(&hub, &format!("{base}/"), &auth);
    assert_eq!(page.status, 200, "{}", page.text());
    let html = page.text();
    assert!(html.contains("OPENSEAT_FIXTURE quarto-markdown"), "{html}");
    // Every file the page names by a relative address is served under
    // the prefix.
    let files = loaded_files(&html);
    assert!(!files.is_empty(), "the page loads no files:\n{html}");
    for file in &files {
        let reply = get(&hub, &format!("{base}/{file}"), &auth);
        assert_eq!(reply.status, 200, "{file}: {}", reply.text());
        assert!(!reply.body.is_empty(), "{file}");
    }
    let notes = get(&hub, &format!("{base}/notes.txt"), &auth);
    assert_eq!(notes.status, 200);
    assert!(notes.text().contains("OPENSEAT_FIXTURE notes"));
    // The redirects of the static rules stay under the prefix.
    let bare = get(&hub, &base, &auth);
    assert_eq!(bare.status, 308);
    assert_eq!(bare.header("location"), Some(format!("{base}/").as_str()));
    let directory = get(&hub, &format!("{base}/extra"), &auth);
    assert_eq!(directory.status, 307);
    assert_eq!(
        directory.header("location"),
        Some(format!("{base}/extra/").as_str())
    );
    assert_eq!(get(&hub, &format!("{base}/extra/"), &auth).status, 200);
    // Nothing of the output is at the root of the host or on the Hub's.
    assert_eq!(get(&hub, "/notes.txt", &auth).status, 404);
    for path in [
        format!("{base}/%2e%2e/%2e%2e/etc/passwd"),
        format!("{base}/..%2f..%2fetc%2fpasswd"),
    ] {
        let reply = get(&hub, &path, &auth);
        assert!(
            matches!(reply.status, 400 | 404),
            "{path}: {}",
            reply.status
        );
        assert!(!reply.text().contains("root:"));
    }
}
