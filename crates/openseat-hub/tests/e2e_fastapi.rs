//! The Hub for real: the `openseat-hub` binary with the testing-only
//! `process` backend, the `openseat` CLI, uv and the package index.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.
//!
//! Part of the neutral suite: with `OPENSEAT_TEST_BACKEND=systemd` it runs
//! on the systemd backend (`scripts/host-tests.sh neutral`), and the parts
//! that name the `process` backend say that they are skipped.

mod common;

use common::{ADMIN_PASSWORD, Hub, http, http_until, project};
use openseat_types::api::SseDecoder;
use std::time::Duration;

const ALICE_PASSWORD: &str = "alice has a long password";
const BOB_PASSWORD: &str = "bob has a long password too";
const SPACE: &str = "api-fixture";
const BROKEN: &str = "raise RuntimeError('the fixture is broken on purpose')\n";

/// Creates an account as the administrator and signs it in on a profile
/// of its own, replacing the one-time password.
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
    let otp = user["one_time_password"].as_str().expect("shown once");
    assert_eq!(user["must_change_password"], true);
    hub.login(name, name, otp, Some(password), false).ok();
}

/// What the space answers on `/`, asked with a token.
fn served(hub: &Hub, token: &str) -> serde_json::Value {
    let bearer = format!("Bearer {token}");
    let reply = hub.space(SPACE, "GET", "/", &[("Authorization", &bearer)]);
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()
}

#[test]
fn a_fastapi_space_lives_through_deploys_failures_changes_and_a_hub_restart() {
    let mut hub = Hub::new();

    // --- check: the testing backend is named with what it lacks ---
    let check = hub.operator(&["check"]);
    assert_eq!(check.code, 0, "{}", check.all());
    if !common::mechanism_only("check names the testing backend and what it lacks") {
        assert!(
            check
                .stdout
                .starts_with("warning: TESTING ONLY: content is not isolated"),
            "{}",
            check.stdout
        );
        for protection in [
            "fs_isolation",
            "distinct_identity",
            "resource_limits",
            "peer_isolation",
            "network_policy",
            "survives_hub_restart",
        ] {
            let line = check
                .stdout
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{protection}:")))
                .unwrap_or_else(|| panic!("{protection} is not reported:\n{}", check.stdout));
            assert!(line.contains("MISSING"), "{line}");
        }
    }
    assert!(check.stdout.contains("python"), "{}", check.stdout);
    assert!(check.stdout.contains("uv: found"), "{}", check.stdout);

    // --- init-admin: the one-time password is printed once ---
    let first = hub.operator(&["init-admin"]).ok();
    let otp = first.stdout.trim().to_owned();
    assert!(otp.len() >= 16, "{otp}");
    let again = hub.operator(&["init-admin"]);
    assert_eq!(again.code, 1);
    assert!(
        again.stderr.contains("already has an administrator"),
        "{}",
        again.stderr
    );

    hub.start();
    if !common::mechanism_only("the Hub's log names the testing backend") {
        assert!(hub.log().contains("TESTING ONLY: content is not isolated"));
    }

    // --- login: a wrong password, then the one-time password is replaced ---
    let wrong = hub.login("admin", "admin", "not the password", None, true);
    assert_ne!(wrong.code, 0);
    assert!(
        wrong.stderr.contains("auth.invalid_credentials"),
        "{}",
        wrong.stderr
    );
    let login = hub
        .login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    assert!(
        login.stderr.contains("The password is changed"),
        "{}",
        login.stderr
    );
    // The one-time password is of no use any more.
    assert_ne!(hub.login("other", "admin", &otp, None, false).code, 0);
    let who = hub.cli("admin", None, &["whoami"], None).ok();
    assert!(who.stdout.contains("admin"), "{}", who.stdout);
    let status = hub.cli("admin", None, &["admin", "status"], None).ok();
    if !common::mechanism_only("`admin status` names the testing backend") {
        assert!(status.stdout.contains("TESTING ONLY"), "{}", status.stdout);
    }

    add_user(&hub, "alice", "publisher", ALICE_PASSWORD);
    add_user(&hub, "bob", "viewer", BOB_PASSWORD);
    let alice = hub.token("alice");
    let bob = hub.token("bob");

    // --- init: the server detects the type from the lockfile ---
    let dir = project(&hub, "fastapi", SPACE);
    hub.cli("alice", Some(&dir), &["init"], None).ok();
    let project_file = std::fs::read_to_string(dir.join("openseat.toml")).unwrap();
    assert!(
        project_file.contains("type = \"fastapi\""),
        "{project_file}"
    );
    assert!(
        project_file.contains(&format!("name = \"{SPACE}\"")),
        "{project_file}"
    );

    // --- G-1: the first deployment builds the environment and serves ---
    let deployed = hub.cli("alice", Some(&dir), &["deploy"], None).ok();
    let url = format!("http://{}/", hub.space_host(SPACE));
    assert!(deployed.all().contains(&url), "{}", deployed.all());
    assert!(
        deployed.all().contains("building environment"),
        "{}",
        deployed.all()
    );
    if !common::mechanism_only("a deployment names the testing backend") {
        assert!(
            deployed.all().contains("TESTING ONLY"),
            "{}",
            deployed.all()
        );
    }

    // A browser without a session is sent to sign in, and after it lands
    // on the page it asked for, with a content session.
    let alice_hub = hub.browser_sign_in("alice", ALICE_PASSWORD);
    let (page, alice_space) = hub.open_space(SPACE, "/?from=test", &alice_hub);
    assert_eq!(page.status, 200, "{:?} {}", page.headers, page.text());
    let answer = page.json();
    assert_eq!(answer["fixture"], "fastapi");
    assert_eq!(answer["version"], "1");
    assert_eq!(answer["greeting"], "hello");
    assert!(alice_space.has("openseat_content"));
    assert!(
        !alice_space.has("openseat_state"),
        "the state cookie is cleared"
    );

    // G-5: a callback whose state is not the cookie's is refused.
    let forged = hub.space(
        SPACE,
        "GET",
        "/.openseat/callback?code=abc&state=one",
        &[
            ("Accept", "text/html"),
            ("Cookie", "openseat_state=another"),
        ],
    );
    // The refusal is a redirect to a page whose address has no code.
    assert_eq!(forged.status, 302, "{}", forged.text());
    assert_eq!(forged.header("location"), Some("/.openseat/refused"));
    assert!(
        forged
            .set_cookies()
            .iter()
            .all(|c| !c.starts_with("openseat_content="))
    );
    let refused = hub.space(
        SPACE,
        "GET",
        "/.openseat/refused",
        &[("Accept", "text/html")],
    );
    assert_eq!(refused.status, 403);

    // G-5: the application never sees the Hub's cookies, the token, or
    // identity headers the client made up.
    let cookie = format!(
        "{}; openseat_session=stolen; theme=dark",
        alice_space.header()
    );
    let echoed = hub.space(
        SPACE,
        "GET",
        "/headers",
        &[
            ("Cookie", &cookie),
            ("X-OpenSeat-User", "mallory"),
            ("X-OpenSeat-Groups", "admins"),
            ("X-OpenSeat-Identity", "forged"),
            ("X-Custom", "kept"),
        ],
    );
    assert_eq!(echoed.status, 200, "{}", echoed.text());
    let seen: Vec<(String, String)> = echoed.json()["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            (
                pair[0].as_str().unwrap().to_lowercase(),
                pair[1].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let all = format!("{seen:?}");
    assert!(!all.contains("openseat_session"), "{all}");
    assert!(!all.contains("openseat_content"), "{all}");
    assert!(!all.contains("openseat_route"), "{all}");
    assert!(!all.contains("stolen"), "{all}");
    assert!(!all.contains("mallory"), "{all}");
    assert!(!all.contains("forged"), "{all}");
    assert!(!all.contains("admins"), "{all}");
    let value = |name: &str| {
        seen.iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(value("x-openseat-user"), Some("alice"), "{all}");
    assert_eq!(value("x-custom"), Some("kept"));
    // The application's own cookie passes.
    assert_eq!(value("cookie"), Some("theme=dark"), "{all}");
    // A token in the header authenticates and is not passed on either.
    let bearer = format!("Bearer {alice}");
    let with_token = hub.space(SPACE, "GET", "/headers", &[("Authorization", &bearer)]);
    assert_eq!(with_token.status, 200);
    assert!(
        !with_token.text().contains(&alice),
        "the token reached the application"
    );

    // --- G-2: the same lockfile again builds nothing ---
    let main_py = std::fs::read_to_string(dir.join("main.py")).unwrap();
    std::fs::write(
        dir.join("main.py"),
        format!("{main_py}\n# second version\n"),
    )
    .unwrap();
    let second = hub.cli("alice", Some(&dir), &["deploy"], None).ok();
    assert!(
        second
            .all()
            .contains("the environment exists already; nothing is built"),
        "{}",
        second.all()
    );
    assert!(
        !second.all().contains("building environment"),
        "{}",
        second.all()
    );
    assert!(second.all().contains("version 2"), "{}", second.all());
    assert_eq!(served(&hub, &alice)["version"], "2");

    // --- G-7, G-8: a version that cannot start changes nothing ---
    std::fs::write(dir.join("main.py"), BROKEN).unwrap();
    let failed = hub.cli("alice", Some(&dir), &["deploy"], None);
    assert_eq!(failed.code, 1, "{}", failed.all());
    for expected in [
        "start",
        "instance.exited_at_start",
        "bundle",
        "the fixture is broken on purpose",
        "keeps serving",
    ] {
        assert!(
            failed.all().contains(expected),
            "no `{expected}` in:\n{}",
            failed.all()
        );
    }
    assert_eq!(served(&hub, &alice)["version"], "2");
    std::fs::write(dir.join("main.py"), &main_py).unwrap();
    // The event log tells the same story as the CLI did.
    let events = hub
        .cli("alice", None, &["--json", "events", "--space", SPACE], None)
        .ok();
    let events: serde_json::Value = serde_json::from_str(&events.stdout).unwrap();
    let failure = events["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "deployment.failed")
        .unwrap_or_else(|| panic!("no failure among {events}"));
    assert_eq!(failure["reason"], "instance.exited_at_start");
    assert_eq!(failure["actor"], "alice");
    let deployments = hub
        .api(
            "GET",
            &format!("/api/v1/spaces/{SPACE}/deployments"),
            Some(&alice),
            None,
        )
        .json();
    let failed_deployment = &deployments["items"][0];
    assert_eq!(failed_deployment["state"], "failed");
    assert_eq!(failed_deployment["phase"], "start");
    assert_eq!(
        failed_deployment["error"]["code"],
        "instance.exited_at_start"
    );
    let failed_id = failed_deployment["id"].as_str().unwrap().to_owned();
    let failed_message = failed_deployment["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(deployments["items"].as_array().unwrap().len(), 3);

    // The deployment's log is kept, and a client that lost its connection
    // goes on after the last event it has.
    let bearer_alice = format!("Bearer {alice}");
    let log_path = format!("/api/v1/deployments/{failed_id}/log");
    let whole = http(
        hub.port,
        "GET",
        &hub.hub_host(),
        &log_path,
        &[("Authorization", &bearer_alice)],
        None,
    );
    assert_eq!(whole.status, 200);
    assert_eq!(whole.header("content-type"), Some("text/event-stream"));
    let frames = SseDecoder::new().push(&whole.body).unwrap();
    let ids: Vec<u64> = frames
        .iter()
        .map(|f| f.id.as_deref().unwrap().parse().unwrap())
        .collect();
    assert_eq!(ids, (1..=frames.len() as u64).collect::<Vec<_>>());
    let last = frames.last().unwrap();
    assert_eq!(last.event, "result");
    let result: serde_json::Value = last.parse().unwrap();
    assert_eq!(result["state"], "failed");
    assert_eq!(result["error"]["code"], "instance.exited_at_start");
    assert!(
        frames
            .iter()
            .any(|f| f.event == "phase" && f.data.contains("\"restore\""))
    );
    let resumed = http(
        hub.port,
        "GET",
        &hub.hub_host(),
        &format!("{log_path}?follow=true"),
        &[("Authorization", &bearer_alice), ("Last-Event-ID", "3")],
        None,
    );
    let rest = SseDecoder::new().push(&resumed.body).unwrap();
    assert_eq!(rest.first().unwrap().id.as_deref(), Some("4"));
    assert_eq!(rest.len(), frames.len() - 3);
    assert_eq!(
        rest.last().unwrap().event,
        "result",
        "a followed log ends with its result"
    );

    // --- settings: a variable replaces the instance; the old one serves meanwhile ---
    hub.cli(
        "alice",
        None,
        &[
            "settings",
            "set",
            "launch.env.GREETING=again",
            "--space",
            SPACE,
        ],
        None,
    )
    .ok();
    assert_eq!(served(&hub, &alice)["greeting"], "again");
    // A dispatch setting applies at once and restarts nothing.
    let before = served(&hub, &alice)["instance"].clone();
    hub.cli(
        "alice",
        None,
        &[
            "settings",
            "set",
            "capacity.max_instances=3",
            "--space",
            SPACE,
        ],
        None,
    )
    .ok();
    assert_eq!(served(&hub, &alice)["instance"], before);
    let shown = hub
        .cli(
            "alice",
            None,
            &["--json", "settings", "get", "--space", SPACE],
            None,
        )
        .ok();
    assert!(
        shown.stdout.contains("\"max_instances\": 3"),
        "{}",
        shown.stdout
    );

    // --- secrets: the value goes in and never comes out ---
    hub.cli(
        "alice",
        None,
        &["secrets", "set", "API_KEY", "--space", SPACE],
        Some("s3cr3t-value"),
    )
    .ok();
    assert_eq!(served(&hub, &alice)["secret"], "s3cr3t-value");
    let listed = hub
        .cli("alice", None, &["secrets", "list", "--space", SPACE], None)
        .ok();
    assert!(listed.stdout.contains("API_KEY"), "{}", listed.stdout);
    assert!(!listed.all().contains("s3cr3t-value"));

    // --- rollback: the first version and its settings come back ---
    let versions = hub
        .cli("alice", None, &["versions", "--space", SPACE], None)
        .ok();
    assert!(
        versions.stdout.contains('1') && versions.stdout.contains('2'),
        "{}",
        versions.stdout
    );
    hub.cli("alice", None, &["rollback", "1", "--space", SPACE], None)
        .ok();
    let rolled_back = served(&hub, &alice);
    assert_eq!(rolled_back["version"], "1");
    assert_eq!(rolled_back["greeting"], "hello");
    assert_eq!(
        rolled_back["secret"], "s3cr3t-value",
        "secrets are the space's, not a version's"
    );

    // --- restart: a fresh instance of the same version ---
    let before = served(&hub, &alice)["instance"].clone();
    hub.cli("alice", None, &["restart", "--space", SPACE], None)
        .ok();
    let after = served(&hub, &alice);
    assert_ne!(after["instance"], before);
    assert_eq!(after["version"], "1");

    // --- logs, events, status ---
    let logs = hub
        .cli("alice", None, &["logs", "--space", SPACE], None)
        .ok();
    assert!(logs.stdout.contains("Uvicorn running"), "{}", logs.all());
    let status = hub
        .cli("alice", None, &["status", "--space", SPACE], None)
        .ok();
    assert!(status.stdout.contains("serving"), "{}", status.stdout);
    assert!(
        status.stdout.contains(after["instance"].as_str().unwrap()),
        "{}",
        status.stdout
    );
    let events = hub
        .cli("alice", None, &["events", "--space", SPACE], None)
        .ok();
    for kind in ["deployment.succeeded", "deployment.failed"] {
        assert!(
            events.stdout.contains(kind),
            "no {kind} in:\n{}",
            events.stdout
        );
    }

    // Followed, both are event streams that begin with what exists.
    let followed = http_until(
        hub.port,
        &hub.hub_host(),
        &format!("/api/v1/spaces/{SPACE}/logs?follow=true"),
        &[("Authorization", &bearer_alice)],
        "Uvicorn running",
        Duration::from_secs(20),
    );
    assert!(followed.contains("text/event-stream"), "{followed}");
    assert!(followed.contains("event: line"), "{followed}");
    assert!(followed.contains("Uvicorn running"), "{followed}");
    let followed = http_until(
        hub.port,
        &hub.hub_host(),
        &format!("/api/v1/spaces/{SPACE}/events?follow=true"),
        &[("Authorization", &bearer_alice)],
        "deployment.failed",
        Duration::from_secs(20),
    );
    assert!(followed.contains("event: event"), "{followed}");
    assert!(followed.contains("deployment.failed"), "{followed}");

    // --- access: private keeps another user out, `all_users` lets them in ---
    let bob_hub = hub.browser_sign_in("bob", BOB_PASSWORD);
    let (denied, bob_space) = hub.open_space(SPACE, "/", &bob_hub);
    assert_eq!(denied.status, 403, "{}", denied.text());
    assert!(!bob_space.has("openseat_content"));
    let bearer_bob = format!("Bearer {bob}");
    assert_eq!(
        hub.space(SPACE, "GET", "/", &[("Authorization", &bearer_bob)])
            .status,
        403
    );
    // To Bob the space does not exist in the API.
    let hidden = hub.api("GET", &format!("/api/v1/spaces/{SPACE}"), Some(&bob), None);
    assert_eq!(hidden.status, 404);
    assert_eq!(hidden.json()["code"], "request.not_found");
    assert!(hidden.json()["request_id"].is_string());
    // Nobody without a session gets in either.
    let anonymous = hub.space(SPACE, "GET", "/", &[]);
    assert!(
        matches!(anonymous.status, 401 | 403),
        "{}",
        anonymous.status
    );

    hub.cli(
        "alice",
        None,
        &["access", "visibility", "all_users", "--space", SPACE],
        None,
    )
    .ok();
    let (allowed, _) = hub.open_space(SPACE, "/", &bob_hub);
    assert_eq!(allowed.status, 200, "{}", allowed.text());
    assert_eq!(allowed.json()["fixture"], "fastapi");
    // Seeing a space is not changing it.
    let visible = hub.api("GET", &format!("/api/v1/spaces/{SPACE}"), Some(&bob), None);
    assert_eq!(visible.status, 200);
    let refused = hub.api(
        "POST",
        &format!("/api/v1/spaces/{SPACE}/restart"),
        Some(&bob),
        None,
    );
    assert_eq!(refused.status, 403);
    assert_eq!(refused.json()["code"], "auth.forbidden");
    // The testing backend is not shown to the world while its safeguards
    // apply: `tests/safeguards.rs` shows the refusal. This Hub has them
    // lifted, as `common` writes for `process` (C64), and then a space may
    // be made public; it is made `all_users` again.
    if !common::mechanism_only("the testing backend lifts its refusal of a public space") {
        let public = hub.cli(
            "alice",
            None,
            &["access", "visibility", "public", "--space", SPACE],
            None,
        );
        assert_eq!(public.code, 0, "{}", public.stderr);
        hub.cli(
            "alice",
            None,
            &["access", "visibility", "all_users", "--space", SPACE],
            None,
        )
        .ok();
    }

    // --- the origin rule of the Hub host ---
    let session = alice_hub.header();
    let cross = http(
        hub.port,
        "POST",
        &hub.hub_host(),
        &format!("/api/v1/spaces/{SPACE}/restart"),
        &[("Cookie", &session), ("Origin", "https://evil.example.com")],
        None,
    );
    assert_eq!(cross.status, 403);
    assert_eq!(cross.json()["code"], "auth.origin_refused");
    let no_origin = http(
        hub.port,
        "POST",
        &hub.hub_host(),
        &format!("/api/v1/spaces/{SPACE}/restart"),
        &[("Cookie", &session)],
        None,
    );
    assert_eq!(no_origin.json()["code"], "auth.origin_refused");
    // The API does not take the session cookie at all, even from the
    // Hub's own origin: it takes a token and nothing else.
    let origin = hub.hub_origin();
    let by_cookie = http(
        hub.port,
        "GET",
        &hub.hub_host(),
        "/api/v1/users/me",
        &[("Cookie", &session), ("Origin", &origin)],
        None,
    );
    assert_eq!(by_cookie.status, 401);
    assert_eq!(by_cookie.json()["code"], "auth.invalid_credentials");
    // The session itself is good: the Hub's own page knows who it is.
    let same = http(
        hub.port,
        "GET",
        &hub.hub_host(),
        "/",
        &[("Cookie", &session), ("Origin", &origin)],
        None,
    );
    assert_eq!(same.status, 200);
    assert!(same.text().contains("alice"), "{}", same.text());
    assert_eq!(same.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(same.header("x-frame-options"), Some("DENY"));
    // A host that is neither the Hub's nor a space's is not served.
    assert_eq!(
        http(hub.port, "GET", "elsewhere.example", "/", &[], None).status,
        421
    );

    // --- G-6: the Hub is killed; the instance keeps running and is adopted ---
    // Changing who has access ended every content session of the space;
    // the browser gets a new one, and keeps it through the restart.
    let cookie = alice_space.header();
    assert_eq!(
        hub.space(SPACE, "GET", "/", &[("Cookie", &cookie)]).status,
        401
    );
    let (page, alice_space) = hub.open_space(SPACE, "/", &alice_hub);
    assert_eq!(page.status, 200);
    let before = served(&hub, &alice);
    hub.kill();
    hub.start();
    let after = hub.wait_for(
        "the adopted instance to serve",
        Duration::from_secs(60),
        || {
            let bearer = format!("Bearer {alice}");
            let reply = hub.space(SPACE, "GET", "/", &[("Authorization", &bearer)]);
            (reply.status == 200).then(|| reply.json())
        },
    );
    assert_eq!(
        after["instance"], before["instance"],
        "the same instance serves"
    );
    let instances = hub
        .api(
            "GET",
            &format!("/api/v1/spaces/{SPACE}/instances"),
            Some(&alice),
            None,
        )
        .json();
    assert_eq!(instances["items"][0]["id"], before["instance"]);
    assert_eq!(instances["items"][0]["state"], "ready");
    // The browser's content session is still good.
    let cookie = alice_space.header();
    assert_eq!(
        hub.space(SPACE, "GET", "/", &[("Cookie", &cookie)]).status,
        200
    );
    // G-8 after a restart: the failed deployment still says why.
    let record = hub
        .api(
            "GET",
            &format!("/api/v1/deployments/{failed_id}"),
            Some(&alice),
            None,
        )
        .json();
    assert_eq!(record["error"]["code"], "instance.exited_at_start");
    assert_eq!(record["error"]["message"], failed_message.as_str());
    assert_eq!(record["error"]["phase"], "start");
    assert!(
        record["error"]["log_tail"]
            .to_string()
            .contains("broken on purpose"),
        "{record}"
    );

    // --- backup: a database another store can open, and the keys ---
    // On Postgres (5.1-D1, C59(6)): the keys, `layout_version` and the
    // `[database]` table, each for the Hub's user alone, and the printed
    // `pg_dump` command; nothing secret in any of them. The dump itself and
    // its restore are `tests/db_copy.rs`'s.
    if common::on_postgres() {
        use std::os::unix::fs::PermissionsExt;
        let backup_dir = hub.dir.path().join("backup");
        let backup = hub.operator(&["backup", backup_dir.to_str().unwrap()]).ok();
        let password = std::fs::read_to_string(hub.dir.path().join("test-database-password"))
            .unwrap()
            .trim()
            .to_owned();
        assert!(!password.is_empty());
        assert!(!backup.all().contains(&password), "{}", backup.all());
        let dump = backup
            .stdout
            .lines()
            .find(|line| line.contains("pg_dump --format=custom"))
            .unwrap_or_else(|| panic!("no pg_dump command: {}", backup.stdout));
        assert!(dump.contains("umask 077"), "{dump}");
        assert!(dump.contains("--exclude-table-data="), "{dump}");
        assert!(backup.stdout.contains("To restore"), "{}", backup.stdout);
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let keys: Vec<_> = backup_dir
            .join("keys")
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert!(keys.len() >= 2, "{keys:?}");
        for file in keys.iter().chain(
            [
                backup_dir.join("layout_version"),
                backup_dir.join("database.toml"),
            ]
            .iter(),
        ) {
            assert_eq!(mode(file), 0o600, "{}", file.display());
            let text = std::fs::read(file).unwrap();
            assert!(
                !String::from_utf8_lossy(&text).contains(&password),
                "{} holds the password",
                file.display()
            );
        }
        let table = std::fs::read_to_string(backup_dir.join("database.toml")).unwrap();
        assert!(
            table.contains("[database]") && table.contains("postgres"),
            "{table}"
        );
        assert!(!backup_dir.join("hub.db").exists());
        // A second backup does not overwrite the first.
        assert_ne!(
            hub.operator(&["backup", backup_dir.to_str().unwrap()]).code,
            0
        );
    } else {
        let backup_dir = hub.dir.path().join("backup");
        let backup = hub.operator(&["backup", backup_dir.to_str().unwrap()]).ok();
        assert!(backup.stdout.contains("To restore"), "{}", backup.stdout);
        assert!(backup_dir.join("keys").read_dir().unwrap().count() >= 2);
        let copy = backup_dir.join("hub.db");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let names: Vec<String> = runtime.block_on(async {
            use openseat_store::repo::UserRepo;
            let store = openseat_store::sqlite::SqliteStore::open(&copy, 0)
                .await
                .expect("the backup opens");
            let users = store.list_users().await.unwrap();
            store.close().await;
            users.into_iter().map(|u| u.name).collect()
        });
        for name in ["admin", "alice", "bob"] {
            assert!(names.iter().any(|n| n == name), "{names:?}");
        }
        // A second backup does not overwrite the first.
        assert_ne!(
            hub.operator(&["backup", backup_dir.to_str().unwrap()]).code,
            0
        );
    }

    // --- logout revokes the token on the server ---
    hub.cli("bob", None, &["logout"], None).ok();
    assert_eq!(
        hub.api("GET", "/api/v1/users/me", Some(&bob), None).status,
        401
    );

    // --- stopping leaves the instance for the next Hub ---
    hub.stop();
    assert!(hub.log().contains("SIGTERM received"));
    if !common::mechanism_only("the instance is a process that names the test's directory") {
        let pattern = format!("{}/", hub.dir.path().display());
        let alive = std::process::Command::new("pgrep")
            .args(["-f", &pattern])
            .output()
            .unwrap();
        assert!(
            alive.status.success(),
            "the instance did not outlive the Hub"
        );
    }
}

/// [4.1-D] Through the client, on the `process` backend with its
/// safeguards in force: a project file that asks for a `public` space is
/// refused with `isolation.protection_missing`, when `openseat deploy`
/// creates the space and, for a space that exists, in the first
/// deployment's plan phase, before anything is built; and so is
/// `openseat access visibility public`. The space stays private.
#[test]
fn on_process_the_client_is_refused_a_public_space() {
    if common::mechanism_only("the testing backend refuses a public space")
        || common::safeguards_need_sqlite("the testing backend refuses a public space")
    {
        return;
    }
    let mut hub = Hub::new().with_safeguards();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let name = "public-fixture";
    let dir = project(&hub, "fastapi", name);
    std::fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"fastapi\"\n\n\
             [access]\nvisibility = \"public\"\n"
        ),
    )
    .unwrap();
    // A space made `public` when it is created is refused as `PUT
    // /access` is.
    let created = hub.cli("admin", Some(&dir), &["deploy"], None);
    assert_ne!(created.code, 0, "{}", created.all());
    assert!(
        created.all().contains("isolation.protection_missing"),
        "{}",
        created.all()
    );
    // A space that exists, private: its first deployment is refused in
    // the plan phase.
    let token = hub.token("admin");
    let made = common::http(
        hub.port,
        "POST",
        common::HUB_HOST,
        "/api/v1/spaces",
        &[
            ("Authorization", &format!("Bearer {token}")),
            ("Content-Type", "application/json"),
        ],
        Some(format!("{{\"name\":\"{name}\",\"type\":\"fastapi\"}}").as_bytes()),
    );
    assert!(made.status < 300, "{}", made.text());
    let deployed = hub.cli("admin", Some(&dir), &["deploy"], None);
    assert_ne!(deployed.code, 0, "{}", deployed.all());
    assert!(
        deployed.all().contains("isolation.protection_missing"),
        "{}",
        deployed.all()
    );
    assert!(
        deployed
            .all()
            .contains("visibility = \"public\"` is refused"),
        "{}",
        deployed.all()
    );
    let public = hub.cli(
        "admin",
        None,
        &["access", "visibility", "public", "--space", name],
        None,
    );
    assert_ne!(public.code, 0, "{}", public.all());
    assert!(
        public.stderr.contains("isolation.protection_missing"),
        "{}",
        public.stderr
    );
    let access = hub
        .cli(
            "admin",
            None,
            &["--json", "access", "show", "--space", name],
            None,
        )
        .ok();
    let access: serde_json::Value = serde_json::from_str(&access.stdout).unwrap();
    assert_eq!(access["visibility"], "private", "{access}");
}
