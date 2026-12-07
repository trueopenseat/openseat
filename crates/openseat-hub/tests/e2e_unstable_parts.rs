//! The unstable parts of the content-type interface, end to end on the
//! `process` backend: a real Hub, the CLI, uv, and Flask applications of
//! operator content types that use them (stage 2a, "The interface", A12).
//!
//! *   `flask-checked.star`: a warm-up request, a health check and a
//!     header for the path prefix.
//! *   `flask-built.star`: an extra build step.
//!
//! The `process` backend has no sandbox. That a build step runs inside
//! the build sandbox, and sees nothing else, is a host test on systemd
//! (`e2e_systemd.rs`).
//!
//! Part of the neutral suite: with `OPENSEAT_TEST_BACKEND=systemd` it runs
//! on the systemd backend (`scripts/host-tests.sh neutral`).

mod common;

#[path = "common/types_dir.rs"]
mod types_dir;

use common::{ADMIN_PASSWORD, Hub, Ran, Reply, http};
use std::path::{Path, PathBuf};
use std::time::Duration;

const ALICE_PASSWORD: &str = "alice has a long password";
const MARKER: &str = "openseat-fixture-flask-checked";
const CONTENT_HOST: &str = "content.test";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

/// A Hub with a directory of content types that holds the two fixture
/// definitions, an administrator and the publisher `alice`.
struct Site {
    hub: Hub,
    _types: tempfile::TempDir,
}

impl Site {
    fn start(mut hub: Hub) -> Site {
        // Not under `/tmp`, which every user of the host may write.
        let holder = types_dir::new();
        let types = holder.path().to_path_buf();
        std::fs::set_permissions(
            &types,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();
        for name in ["flask-checked.star", "flask-built.star"] {
            std::fs::copy(
                fixtures().join("flask-checked").join(name),
                types.join(name),
            )
            .unwrap();
            // A copy keeps the source's mode, which a checkout made with
            // another umask leaves open to the group; the Hub skips a
            // definition others can write.
            std::fs::set_permissions(
                types.join(name),
                <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o644),
            )
            .unwrap();
        }
        let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
        config.push_str(&format!(
            "\n[content_types]\ndir = \"{}\"\n",
            types.display()
        ));
        std::fs::write(hub.config_path(), config).unwrap();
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
        let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
        let otp = user["one_time_password"].as_str().unwrap();
        hub.login("alice", "alice", otp, Some(ALICE_PASSWORD), false)
            .ok();
        Site {
            hub,
            _types: holder,
        }
    }

    /// A project of the fixture application for the type `kind`.
    fn project(&self, space: &str, kind: &str) -> PathBuf {
        let dir = self.hub.dir.path().join("projects").join(space);
        std::fs::create_dir_all(&dir).unwrap();
        // The application is the checked fixture's; the dependencies and
        // their lockfile are the Flask fixture's.
        for name in ["pyproject.toml", "uv.lock"] {
            std::fs::copy(fixtures().join("flask").join(name), dir.join(name)).unwrap();
        }
        for name in ["app.py", "build_step.py", "seed.txt"] {
            std::fs::copy(fixtures().join("flask-checked").join(name), dir.join(name)).unwrap();
        }
        std::fs::write(
            dir.join("openseat.toml"),
            format!("schema_version = 1\n\n[space]\nname = \"{space}\"\ntype = \"{kind}\"\n"),
        )
        .unwrap();
        dir
    }

    fn deploy(&self, dir: &Path) -> Ran {
        self.hub.cli("alice", Some(dir), &["deploy"], None)
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.hub.token("alice"))
    }

    fn get(&self, space: &str, path: &str) -> Reply {
        self.hub
            .space(space, "GET", path, &[("Authorization", &self.bearer())])
    }

    fn info(&self, space: &str) -> serde_json::Value {
        let reply = self.get(space, "/info");
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    }
}

fn paths(info: &serde_json::Value) -> Vec<String> {
    info["order"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_type_with_a_warm_up_and_a_health_check_is_warmed_once_and_an_instance_that_turns_unhealthy_is_replaced()
 {
    let site = Site::start(Hub::new());
    // Both definitions were loaded at start, each with its notice.
    let listed = site
        .hub
        .cli("admin", None, &["--json", "content-types", "list"], None)
        .ok();
    let listed: serde_json::Value = serde_json::from_str(&listed.stdout).unwrap();
    let unstable = |name: &str| {
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed: {listed}"))["unstable"]
            .clone()
    };
    assert_eq!(
        unstable("flask-checked"),
        serde_json::json!([
            "health = http_get(...)",
            "routing(base_path_header = ...)",
            "warmup = http_get(...)"
        ])
    );
    assert_eq!(
        unstable("flask-built"),
        serde_json::json!(["build = [step(...)]"])
    );

    let dir = site.project("checked", "flask-checked");
    site.deploy(&dir).ok();
    let page = site.get("checked", "/");
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains(MARKER));

    // The order of what the application was asked: the readiness check,
    // then the one warm-up request, and only then anything else.
    let first = site.info("checked");
    assert_eq!(first["content_type"], "flask-checked");
    let order = paths(&first);
    assert_eq!(order[0], "/", "{order:?}");
    assert_eq!(order[1], "/warm", "{order:?}");
    assert_eq!(first["counts"]["/warm"], 1, "{first}");
    assert!(!order[..1].contains(&"/healthz".to_owned()));

    // The health check is repeated while the instance is ready, about
    // once a second; the warm-up is not.
    let instance = first["instance"].as_str().unwrap().to_owned();
    let later = site
        .hub
        .wait_for("three health checks", Duration::from_secs(30), || {
            let info = site.info("checked");
            (info["counts"]["/healthz"].as_u64().unwrap_or(0) >= 3).then_some(info)
        });
    assert_eq!(later["instance"], instance.as_str());
    assert_eq!(later["counts"]["/warm"], 1, "{later}");

    // The application turns unhealthy while its process keeps running:
    // after two failed checks the instance counts as crashed, and another
    // one, warmed up like the first, takes its place.
    let broken = site.hub.space(
        "checked",
        "POST",
        "/break",
        &[("Authorization", &site.bearer())],
    );
    assert_eq!(broken.status, 200, "{}", broken.text());
    let replaced = site
        .hub
        .wait_for("another instance", Duration::from_secs(60), || {
            let reply = site.get("checked", "/info");
            if reply.status != 200 {
                return None;
            }
            let info = reply.json();
            (info["instance"] != instance.as_str()).then_some(info)
        });
    let order = paths(&replaced);
    assert_eq!(
        order[..2],
        ["/".to_owned(), "/warm".to_owned()],
        "{order:?}"
    );
    assert_eq!(replaced["counts"]["/warm"], 1, "{replaced}");
    // The space's events say why.
    let events = site
        .hub
        .cli("alice", Some(&dir), &["--json", "events"], None)
        .ok();
    assert!(
        events.stdout.contains("instance.health_check_failed")
            && events.stdout.contains("unhealthy"),
        "{}",
        events.stdout
    );
}

#[test]
fn a_type_that_names_a_base_path_header_gets_the_prefix_there_under_a_path_and_an_empty_value_on_a_host_of_its_own()
 {
    // `host` mode: every space under a path of one content host.
    let site = Site::start(Hub::with_content(&format!(
        "mode = \"host\"\nhost = \"{CONTENT_HOST}\"\n"
    )));
    let dir = site.project("checked", "flask-checked");
    site.deploy(&dir).ok();
    let host = format!("{CONTENT_HOST}:{}", site.hub.port);
    let bearer = site.bearer();
    let reply = http(
        site.hub.port,
        "GET",
        &host,
        "/s/checked/info",
        &[
            ("Authorization", &bearer),
            // What a browser claims is not what the application reads.
            ("X-Script-Name", "/admin"),
        ],
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let info = reply.json();
    assert_eq!(info["script_names"], serde_json::json!(["/s/checked"]));
    assert_eq!(info["forwarded_prefix"], "/s/checked");
    // The prefix was removed from the path, as the type's default says.
    assert_eq!(info["path"], "/info");
    drop(site);

    // `subdomain` mode: a host of the space's own, and no prefix. The
    // header is there and empty, so the application need not guess.
    let site = Site::start(Hub::new());
    let dir = site.project("checked", "flask-checked");
    site.deploy(&dir).ok();
    let reply = site.hub.space(
        "checked",
        "GET",
        "/info",
        &[
            ("Authorization", &site.bearer()),
            ("X-Script-Name", "/admin"),
        ],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["script_names"], serde_json::json!([""]));
}

#[test]
fn a_build_step_of_the_type_runs_after_the_restore_reads_the_bundle_and_a_failing_one_fails_the_deployment()
 {
    let site = Site::start(Hub::new());
    let dir = site.project("built", "flask-built");
    if common::test_backend() == common::TestBackend::Podman {
        // A `podman` backend refuses a type's own build steps when the
        // deployment is planned, with the plan's own code (C138(10)), and
        // nothing of the space serves.
        let refused = site.deploy(&dir);
        assert_ne!(refused.code, 0, "{}", refused.all());
        let said = refused.all();
        assert!(said.contains("plan.tool_unavailable"), "{said}");
        assert!(said.contains("does not run them"), "{said}");
        assert!(!said.contains("request.invalid"), "{said}");
        assert!(!said.contains("build step: seed"), "{said}");
        return;
    }
    let deployed = site.deploy(&dir).ok();
    let said = deployed.all();
    assert!(
        said.contains("build step 1 of 1 of the content type"),
        "{said}"
    );
    assert!(said.contains("build step: seed seed-1"), "{said}");
    // The publisher reads the program's name, not the command, which is
    // text of the operator's definition.
    assert!(
        said.contains("build step 1 of 1 of the content type: python\n"),
        "{said}"
    );
    assert!(!said.contains("build_step.py"), "{said}");
    // What the step wrote into the environment, from a file of the
    // bundle and a variable of the step, is there when the application
    // runs.
    let info = site.info("built");
    assert_eq!(info["built"], "built-by-step:seed-1");
    assert_eq!(info["content_type"], "flask-built");

    // The environment belongs to this bundle: another bundle with the
    // same lockfile is built anew, and gets its own result.
    std::fs::write(dir.join("seed.txt"), "seed-2\n").unwrap();
    let again = site.deploy(&dir).ok();
    assert!(
        again.all().contains("build step: seed seed-2"),
        "{}",
        again.all()
    );
    let info = site
        .hub
        .wait_for("the new version", Duration::from_secs(60), || {
            let info = site.info("built");
            (info["built"] == "built-by-step:seed-2").then_some(info)
        });
    assert_eq!(info["content_type"], "flask-built");

    // A space of the plain type with the same lockfile shares nothing
    // with it: its environment has no file of the step.
    let envs = site.hub.data_dir().join("envs");
    let with_file = |name: &str| {
        std::fs::read_dir(&envs)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().join(name).exists())
            .count()
    };
    assert_eq!(with_file("built.txt"), 2);

    // A step that fails: the deployment fails in its restore phase, says
    // which step, and the version that serves stays.
    std::fs::write(dir.join("seed.txt"), "fail\n").unwrap();
    let failed = site.deploy(&dir);
    assert_ne!(failed.code, 0, "{}", failed.all());
    let said = failed.all();
    assert!(said.contains("restore.package_build_failed"), "{said}");
    assert!(said.contains("build step 1 of the content type"), "{said}");
    assert!(said.contains("ended with status 3"), "{said}");
    assert!(
        said.contains("of the content type (`python`)") && !said.contains("build_step.py"),
        "{said}"
    );
    assert_eq!(site.info("built")["built"], "built-by-step:seed-2");
    // Nothing of the failed build is left.
    assert_eq!(with_file("built.txt"), 2);
}
