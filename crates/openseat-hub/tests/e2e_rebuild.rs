//! Rebuilding for real (stage 4, C41): the `openseat-hub` binary, the
//! `openseat` CLI and two FastAPI spaces, rebuilt one after the other while
//! a client asks each for a page every 100 ms.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.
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
