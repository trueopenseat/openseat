//! Rebuilding for real (stage 4, C41): the `openseat-hub` binary, the
//! `openseat` CLI and two FastAPI spaces, rebuilt one after the other while
//! a client asks each for a page every 100 ms.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`. The last
//! test, of an uploaded program, builds nothing and needs no network.
//!
//! Part of the neutral suite: with `OPENSEAT_TEST_BACKEND=systemd` it runs
//! on the systemd backend (`scripts/host-tests.sh neutral`).

mod common;

use common::{ADMIN_PASSWORD, Hub, project};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const SPACES: [&str; 2] = ["rebuilt-one", "rebuilt-two"];

fn project_file(name: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"fastapi\"\n")
}

#[test]
fn two_spaces_are_rebuilt_with_their_settings_and_serve_every_request_meanwhile() {
    let mut hub = Hub::new();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let token = hub.token("admin");
    let bearer = format!("Bearer {token}");

    for name in SPACES {
        let dir = project(&hub, "fastapi", name);
        std::fs::write(dir.join("openseat.toml"), project_file(name)).unwrap();
        hub.cli("admin", Some(&dir), &["deploy"], None).ok();
        // A setting the project file does not have: the rebuild keeps it.
        hub.cli(
            "admin",
            None,
            &[
                "settings",
                "set",
                "launch.env.GREETING=kept",
                "--space",
                name,
            ],
            None,
        )
        .ok();
        let page = hub.space(name, "GET", "/", &[("Authorization", &bearer)]);
        assert_eq!(page.status, 200, "{}", page.text());
        assert_eq!(page.json()["greeting"], "kept");
    }

    // A client asks each space every 100 ms while they are rebuilt.
    let done = AtomicBool::new(false);
    let failures = std::thread::scope(|scope| {
        let asking = scope.spawn(|| {
            let mut failures = Vec::new();
            let mut asked = 0;
            while !done.load(Ordering::SeqCst) {
                for name in SPACES {
                    let page = hub.space(name, "GET", "/", &[("Authorization", &bearer)]);
                    asked += 1;
                    if page.status != 200 {
                        failures.push(format!("{name}: {} {}", page.status, page.text()));
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            (asked, failures)
        });
        let rebuilt = hub.cli(
            "admin",
            None,
            &["admin", "rebuild", SPACES[0], SPACES[1]],
            None,
        );
        done.store(true, Ordering::SeqCst);
        let (asked, failures) = asking.join().unwrap();
        assert_eq!(rebuilt.code, 0, "{}", rebuilt.all());
        for name in SPACES {
            assert!(
                rebuilt.stdout.contains(&format!("{name}: succeeded")),
                "{}",
                rebuilt.all()
            );
        }
        assert!(
            rebuilt.stdout.contains("2 succeeded, 0 failed, 0 skipped"),
            "{}",
            rebuilt.all()
        );
        assert!(asked >= 2, "the client asked {asked} times");
        failures
    });
    assert!(failures.is_empty(), "requests failed: {failures:?}");

    for name in SPACES {
        // A new version, by the administrator, with the trigger `rebuild`,
        // and the settings the space had.
        let page = hub.space(name, "GET", "/", &[("Authorization", &bearer)]);
        assert_eq!(page.status, 200, "{}", page.text());
        assert_eq!(page.json()["version"], "2");
        assert_eq!(page.json()["greeting"], "kept");
        let deployments = hub.api(
            "GET",
            &format!("/api/v1/spaces/{name}/deployments"),
            Some(&token),
            None,
        );
        assert_eq!(deployments.status, 200, "{}", deployments.text());
        let newest = &deployments.json()["items"][0];
        assert_eq!(newest["trigger"], "rebuild", "{newest}");
        assert_eq!(newest["user"], "admin");
        assert_eq!(newest["keep_settings"], true);
        assert_eq!(newest["state"], "succeeded");
    }
    common::delete_spaces(&mut hub);
}

/// A rebuild takes only the spaces its credential opens, and shows only
/// those (design AC6, D9).
#[test]
fn a_rebuild_takes_only_spaces_its_credential_opens() {
    let mut hub = Hub::new();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let token = hub.token("admin");
    for name in SPACES {
        let dir = project(&hub, "fastapi", name);
        std::fs::write(dir.join("openseat.toml"), project_file(name)).unwrap();
        hub.cli("admin", Some(&dir), &["deploy"], None).ok();
    }
    let [one, two] = SPACES;
    let narrow = |entries: &[&str]| -> String {
        let body = serde_json::json!({"label": "narrow", "scopes": entries}).to_string();
        let made = hub.api("POST", "/api/v1/tokens", Some(&token), Some(&body));
        assert_eq!(made.status, 201, "{}", made.text());
        made.json()["value"].as_str().unwrap().to_owned()
    };
    let start = |token: &str, body: serde_json::Value| {
        hub.api(
            "POST",
            "/api/v1/admin/rebuilds",
            Some(token),
            Some(&body.to_string()),
        )
    };
    // The names a rebuild shows the holder of `token`, once it is over.
    let shown = |token: &str, id: &str| -> Vec<String> {
        for _ in 0..600 {
            let got = hub.api(
                "GET",
                &format!("/api/v1/admin/rebuilds/{id}"),
                Some(token),
                None,
            );
            assert_eq!(got.status, 200, "{}", got.text());
            let body = got.json();
            if body["state"] != "running" {
                return body["spaces"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s["space"].as_str().unwrap().to_owned())
                    .collect();
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!("the rebuild did not end");
    };
    let id_of = |reply: &common::Reply| reply.json()["id"].as_str().unwrap().to_owned();

    // It opens one space and may deploy there.
    let one_only = narrow(&["server.rebuilds.manage", &format!("space.deploy:{one}")]);
    let hidden = start(&one_only, serde_json::json!({"spaces": [two]}));
    let missing = start(&one_only, serde_json::json!({"spaces": ["nothere"]}));
    assert_eq!(hidden.status, 404, "{}", hidden.text());
    assert_eq!(missing.status, 404, "{}", missing.text());
    assert_eq!(
        hidden.json()["message"]
            .as_str()
            .unwrap()
            .replace(two, "nothere"),
        missing.json()["message"].as_str().unwrap()
    );
    let all = start(&one_only, serde_json::json!({"all": true}));
    assert_eq!(all.status, 202, "{}", all.text());
    assert_eq!(shown(&token, &id_of(&all)), [one]);

    // Started by the whole credential, read by the narrow one.
    let both = start(&token, serde_json::json!({"all": true}));
    assert_eq!(both.status, 202, "{}", both.text());
    let id = id_of(&both);
    assert_eq!(shown(&token, &id), [one, two]);
    let reader = narrow(&["server.status.read", &format!("space.open:{one}")]);
    assert_eq!(shown(&reader, &id), [one]);

    // A scope that opens every space but deploys in none redeploys
    // nothing, and says why for each.
    let looks = narrow(&["server.rebuilds.manage", "read"]);
    let skipped = start(&looks, serde_json::json!({"all": true}));
    assert_eq!(skipped.status, 202, "{}", skipped.text());
    let id = id_of(&skipped);
    assert_eq!(shown(&token, &id), [one, two]);
    let got = hub.api(
        "GET",
        &format!("/api/v1/admin/rebuilds/{id}"),
        Some(&token),
        None,
    );
    for space in got.json()["spaces"].as_array().unwrap() {
        assert_eq!(space["state"], "skipped", "{space}");
        assert_eq!(
            space["reason"], "the account that started the rebuild may not deploy to this space",
            "{space}"
        );
    }

    let none = narrow(&["server.rebuilds.manage"]);
    let empty = start(&none, serde_json::json!({"all": true}));
    assert_eq!(empty.status, 202, "{}", empty.text());
    assert_eq!(shown(&token, &id_of(&empty)), Vec::<String>::new());
}

/// A rebuild asks whether the account that started it may put an uploaded
/// program into service, and not the space's owner, who may (RS-38).
#[test]
fn a_rebuild_skips_a_program_its_starter_may_not_deploy() {
    if common::left_out_on_podman(
        "the uploaded program: this kind runs none until its own piece",
        "RS-32",
    ) {
        return;
    }
    let mut hub = Hub::new();
    hub.allow_uploads(true);
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let token = hub.token("admin");
    let make_role = |body: serde_json::Value| {
        let made = hub.api(
            "POST",
            "/api/v1/roles",
            Some(&token),
            Some(&body.to_string()),
        );
        assert_eq!(made.status, 201, "{}", made.text());
    };
    make_role(serde_json::json!({
        "kind": "space", "name": "binary-deployer",
        "permissions": ["space.open", "space.deploy", "space.deploy_binary"],
    }));
    // Its reach bounds what an access rule can give its holder.
    make_role(serde_json::json!({
        "kind": "server", "name": "rebuilder", "reach": "binary-deployer",
        "permissions": ["server.rebuilds.manage"],
    }));
    hub.add_account(&token, "starter", "rebuilder");
    // The rebuild needs a sign-in with `--admin`, as every such act.
    hub.login("starter", "starter", ADMIN_PASSWORD, None, true)
        .ok();

    // The administrator owns the space and brings the program.
    let space = "finished";
    let program = common::finished_program("");
    let dir = common::finished_project(&hub, space, "script-rust", &program);
    hub.cli("admin", Some(&dir), &["deploy"], None).ok();
    let is_now = |role: &str| {
        let grant = [
            "access", "grant", "--user", "starter", "--role", role, "--space", space,
        ];
        hub.cli("admin", None, &grant, None).ok();
    };
    let rebuild = || {
        let started = hub.api(
            "POST",
            "/api/v1/admin/rebuilds",
            Some(&hub.token("starter")),
            Some(&serde_json::json!({ "spaces": [space] }).to_string()),
        );
        assert_eq!(started.status, 202, "{}", started.text());
        let id = started.json()["id"].as_str().unwrap().to_owned();
        hub.wait_for("the rebuild to end", Duration::from_secs(120), || {
            let path = format!("/api/v1/admin/rebuilds/{id}");
            let body = hub.api("GET", &path, Some(&token), None).json();
            (body["state"] != "running").then(|| body["spaces"][0].clone())
        })
    };
    let newest = || {
        let path = format!("/api/v1/spaces/{space}/versions");
        hub.api("GET", &path, Some(&token), None).json()["items"][0].clone()
    };

    is_now("collaborator");
    let skipped = rebuild();
    assert_eq!(skipped["state"], "skipped", "{skipped}");
    let reason = skipped["reason"].as_str().unwrap();
    assert!(
        reason.contains("lacks the permission `space.deploy_binary`"),
        "{reason}"
    );
    assert_eq!(newest()["number"], 1);

    // With the permission the same person rebuilds it: the same program.
    is_now("binary-deployer");
    let rebuilt = rebuild();
    assert_eq!(rebuilt["state"], "succeeded", "{rebuilt}");
    let version = newest();
    assert_eq!(version["number"], 2, "{version}");
    assert_eq!(version["program"]["sha256"], common::sha256(&program));
    common::delete_spaces(&mut hub);
}
