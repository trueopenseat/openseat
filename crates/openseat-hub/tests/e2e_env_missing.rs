//! Environments that are not on disk (a restore without `envs/`, a
//! directory removed by hand), with the `openseat-hub` binary and the
//! `openseat` CLI: a start says so with a code of its own, is no crash of
//! the application, and goes on once the environment is there again; and
//! `openseat admin rebuild --all` builds what is missing.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.
//!
//! The tests take trees out of the data directory of a Hub of their own,
//! so they run on the `process` backend only.

mod common;

use common::{ADMIN_PASSWORD, Hub, Reply, project};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const CODE: &str = "backend.environment_missing";
const JOB: &str = "job-gone";

fn started() -> Hub {
    let mut hub = Hub::new();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub
}

/// Deploys a FastAPI space; `more` is added to its project file.
fn deploy_service(hub: &Hub, name: &str, more: &str) {
    let dir = project(hub, "fastapi", name);
    let text = format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"fastapi\"\n");
    std::fs::write(dir.join("openseat.toml"), text + more).unwrap();
    hub.cli("admin", Some(&dir), &["deploy"], None).ok();
}

/// Deploys a job in Python, whose environment is another than a service's.
fn deploy_job(hub: &Hub) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/script-python");
    let dir = hub.dir.path().join("projects").join(JOB);
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["main.py", "pyproject.toml", "uv.lock"] {
        std::fs::copy(fixture.join(name), dir.join(name)).unwrap();
    }
    let text = format!(
        "schema_version = 1\n\n[space]\nname = \"{JOB}\"\ntype = \"script-python\"\n\n\
         [runtime]\npython = \"{}\"\n",
        common::python_version()
    );
    std::fs::write(dir.join("openseat.toml"), text).unwrap();
    hub.cli("admin", Some(&dir), &["deploy"], None).ok();
}

fn envs(hub: &Hub) -> PathBuf {
    hub.data_dir().join("envs")
}

fn trees(hub: &Hub) -> BTreeSet<String> {
    std::fs::read_dir(envs(hub))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

/// Ends the instances of this test's Hub, which outlive it: they run from
/// its own `envs/`.
fn end_instances(hub: &Hub) {
    let _ = Command::new("pkill")
        .args(["-9", "-f", &format!("{}/", envs(hub).display())])
        .status();
}

/// Stops the Hub and its instances and takes its environments away.
fn lose_environments(hub: &mut Hub) -> PathBuf {
    hub.stop();
    end_instances(hub);
    let away = hub.data_dir().join("envs-away");
    std::fs::rename(envs(hub), &away).unwrap();
    std::fs::create_dir(envs(hub)).unwrap();
    away
}

/// Removes a directory of environments or one of them: their directories
/// are read-only.
fn remove_tree(path: &Path) {
    for (program, args) in [("chmod", ["-R", "u+w"]), ("rm", ["-r", "-f"])] {
        let done = Command::new(program).args(args).arg(path).status().unwrap();
        assert!(done.success(), "{program} {}", path.display());
    }
}

fn ask(hub: &Hub, name: &str, accept: &str) -> Reply {
    let bearer = format!("Bearer {}", hub.token("admin"));
    hub.space(
        name,
        "GET",
        "/",
        &[("Authorization", &bearer), ("Accept", accept)],
    )
}

fn events(hub: &Hub, kind: &str) -> Vec<serde_json::Value> {
    let reply = hub.api(
        "GET",
        "/api/v1/events?since=1970-01-01T00:00:00Z&limit=500",
        Some(&hub.token("admin")),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let page = reply.json();
    assert!(page["next"].is_null(), "one page holds every event");
    let items = page["items"].as_array().unwrap();
    items
        .iter()
        .filter(|event| event["kind"] == kind)
        .cloned()
        .collect()
}

fn missing_line(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.contains("without their environment"))
        .collect()
}

#[test]
fn a_missing_environment_is_said_is_no_crash_and_is_found_again() {
    if common::mechanism_only("the environments are taken out of the test's own data directory") {
        return;
    }
    let mut hub = started();
    deploy_service(&hub, "gone", "");
    deploy_service(&hub, "gone-warm", "\n[capacity]\nmin_instances = 1\n");
    deploy_job(&hub);
    assert_eq!(ask(&hub, "gone", "application/json").status, 200);
    let whole = hub.operator(&["check"]);
    assert!(missing_line(&whole.stdout).is_empty(), "{}", whole.stdout);
    assert!(missing_line(&hub.log()).is_empty(), "{}", hub.log());

    let away = lose_environments(&mut hub);
    let check = hub.operator(&["check"]);
    let said = missing_line(&check.stdout);
    assert_eq!(said.len(), 1, "{}", check.stdout);
    assert!(said[0].contains("3 spaces"), "{}", said[0]);
    assert_eq!(check.code, 1, "it is a problem to fix: {}", check.all());
    hub.start();
    let log = hub.log();
    let said = missing_line(&log);
    assert_eq!(said.len(), 1, "said once: {log}");
    assert!(said[0].contains("3"), "{}", said[0]);

    // Asked for longer than a crash loop needs to show: always the cause,
    // never the bundle's fault.
    let data_dir = hub.data_dir().display().to_string();
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until {
        let reply = ask(&hub, "gone", "application/json");
        assert_eq!(reply.status, 503, "{}", reply.text());
        let error = reply.json();
        assert_eq!(error["code"], CODE, "{error}");
        assert_eq!(error["fault"], "operator", "{error}");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("openseat admin rebuild --all"),
            "{message}"
        );
        assert!(!reply.text().contains(&data_dir), "{}", reply.text());
        let page = ask(&hub, "gone", "text/html");
        assert_eq!(page.status, 503);
        assert!(!page.text().contains(&data_dir), "{}", page.text());
        assert!(!page.text().contains("envs"), "{}", page.text());
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(events(&hub, "space.crash_loop").is_empty());
    // The space that keeps an instance is tried again without a visitor, at
    // most every few seconds; each try is a refusal and no process.
    let failed = events(&hub, "instance.start_failed");
    assert!(!failed.is_empty() && failed.len() <= 12, "{failed:?}");
    assert!(
        failed
            .iter()
            .all(|event| event["detail"]["refused"] == true),
        "{failed:?}"
    );

    let run = hub.cli("admin", None, &["run", JOB, "--follow"], None);
    assert_ne!(run.code, 0, "{}", run.all());
    let runs = hub.api(
        "GET",
        &format!("/api/v1/spaces/{JOB}/runs"),
        Some(&hub.token("admin")),
        None,
    );
    assert_eq!(runs.json()["items"][0]["reason"], CODE, "{}", runs.text());

    // The directory is back, as a shared one that was briefly away: the
    // next requests find it, and nothing needs a restart.
    std::fs::remove_dir(envs(&hub)).unwrap();
    std::fs::rename(&away, envs(&hub)).unwrap();
    for name in ["gone", "gone-warm"] {
        hub.wait_for(
            "the space to be served again",
            // The longest pause between two looks is half a minute.
            Duration::from_secs(45),
            || (ask(&hub, name, "application/json").status == 200).then_some(()),
        );
    }
    hub.cli("admin", None, &["run", JOB, "--follow"], None).ok();
    common::delete_spaces(&mut hub);
}

#[test]
fn rebuild_all_builds_every_missing_environment() {
    if common::mechanism_only("the environments are taken out of the test's own data directory") {
        return;
    }
    let mut hub = started();
    // Two spaces of one environment, and one of another.
    deploy_service(&hub, "one", "");
    deploy_service(&hub, "two", "");
    deploy_job(&hub);
    let before = trees(&hub);
    assert_eq!(before.len(), 2, "{before:?}");

    // Every tree is gone; then each but one, which is used again.
    for all in [true, false] {
        if all {
            let away = lose_environments(&mut hub);
            remove_tree(&away);
        } else {
            hub.stop();
            end_instances(&hub);
            for tree in trees(&hub).iter().skip(1) {
                remove_tree(&envs(&hub).join(tree));
            }
            assert_eq!(trees(&hub).len(), 1);
        }
        hub.start();
        let rebuilt = hub.cli("admin", None, &["admin", "rebuild", "--all"], None);
        assert_eq!(rebuilt.code, 0, "{}", rebuilt.all());
        assert!(
            rebuilt.stdout.contains("3 succeeded, 0 failed, 0 skipped"),
            "{}",
            rebuilt.all()
        );
        for name in ["one", "two"] {
            hub.wait_for("the space to be served", Duration::from_secs(30), || {
                (ask(&hub, name, "application/json").status == 200).then_some(())
            });
        }
        hub.cli("admin", None, &["run", JOB, "--follow"], None).ok();
    }
    common::delete_spaces(&mut hub);
}
