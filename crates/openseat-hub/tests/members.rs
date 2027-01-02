//! A Hub as a member of its database (stage 5, piece 5.2a2), with one
//! Hub: its row in `nodes` across starts, stops and kills, the lock in
//! its runtime directory, `admin nodes`, and `check`.
//!
//! These tests run on SQLite, and on PostgreSQL when
//! `OPENSEAT_TEST_POSTGRES` names a server. Several Hubs on one database
//! are in `e2e_postgres.rs`.

mod common;
#[path = "common/types_dir.rs"]
mod types_dir;

use common::*;
use std::time::{Duration, Instant};

const PASSWORD: &str = "the administrator's long password";

/// An administrator signed in with the CLI; their token.
fn admin(hub: &mut Hub) -> String {
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(PASSWORD), true).ok();
    hub.token("admin")
}

/// What `GET /admin/nodes` lists.
fn nodes(hub: &Hub, token: &str) -> Vec<serde_json::Value> {
    let reply = hub.api("GET", "/api/v1/admin/nodes", Some(token), None);
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["nodes"].as_array().unwrap().clone()
}

/// The rows without the age of the heartbeat, which moves, and without
/// what the member says of its data directory, which is there from its
/// first heartbeat on (piece 5.2b1), and of its instances, which is a few
/// seconds old (piece 5.2c2).
fn steady(mut rows: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    for row in &mut rows {
        if let Some(row) = row.as_object_mut() {
            row.remove("heartbeat_age_ms");
            row.remove("storage");
            row.remove("warnings");
            row.remove("instances");
        }
    }
    rows
}

fn text(node: &serde_json::Value, key: &str) -> String {
    node[key].as_str().unwrap_or("").to_owned()
}

/// [5.2a2] A Hub whose configuration has no `[node]` and no `[cluster]`
/// table, as every configuration of 5.1, starts on a new database and
/// is the one member; `openseat admin nodes` lists it, for an
/// administrator with the `admin` scope and for nobody else. On SQLite
/// its name is `local`. (A start on the database of 5.1 is the test
/// of the release before, below and in `e2e_postgres.rs`.)
#[test]
fn a_hub_without_a_node_table_is_the_one_member_and_admin_nodes_lists_it() {
    let mut hub = Hub::new();
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    assert!(!config.contains("[node]") && !config.contains("[cluster]"));
    let token = admin(&mut hub);
    let listed = nodes(&hub, &token);
    assert_eq!(listed.len(), 1, "{listed:?}");
    let node = &listed[0];
    assert_eq!(text(node, "state"), "active");
    assert_eq!(node["this"], true);
    assert!(node["pid"].as_u64().unwrap() > 1);
    if on_postgres() {
        assert!(!text(node, "name").is_empty());
        assert!(node["heartbeat_age_ms"].as_u64().unwrap() < 30_000);
    } else {
        assert_eq!(text(node, "name"), "local");
        assert!(node.get("heartbeat_age_ms").is_none(), "{node}");
    }
    let shown = hub.cli("admin", None, &["admin", "nodes"], None).ok();
    assert!(shown.stdout.contains("NODE"), "{}", shown.all());
    assert!(
        shown.stdout.contains(&format!("{} *", text(node, "name"))),
        "{}",
        shown.all()
    );
    assert!(shown.stdout.contains("active"), "{}", shown.all());
    // The status names the node as well.
    let status = hub.api("GET", "/api/v1/admin/status", Some(&token), None);
    assert!(
        status.text().contains(&text(node, "name")),
        "{}",
        status.text()
    );
    // Without a token nothing is listed.
    assert_eq!(
        hub.api("GET", "/api/v1/admin/nodes", None, None).status,
        401
    );
    // Nor for an administrator's token without the `admin` scope.
    let plain = hub.api(
        "POST",
        "/api/v1/tokens",
        Some(&token),
        Some("{\"label\":\"no admin scope\",\"scopes\":[\"read\",\"deploy\"]}"),
    );
    assert_eq!(plain.status, 201, "{}", plain.text());
    let plain = plain.json()["value"].as_str().unwrap().to_owned();
    let refused = hub.api("GET", "/api/v1/admin/nodes", Some(&plain), None);
    assert_eq!(refused.status, 403, "{}", refused.text());
    // Nor for a signed-in user who is no administrator.
    let made = hub
        .cli(
            "admin",
            None,
            &[
                "--json", "admin", "users", "create", "vera", "--role", "viewer",
            ],
            None,
        )
        .ok();
    let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
    let otp = user["one_time_password"].as_str().expect("shown once");
    hub.login("vera", "vera", otp, Some("vera's own long password"), false)
        .ok();
    let refused = hub.api("GET", "/api/v1/admin/nodes", Some(&hub.token("vera")), None);
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert_eq!(refused.json()["code"], "auth.forbidden");
}

/// [C120(1)] The first start after an upgrade serves: a Hub on the
/// SQLite database of the release before, at migration 20, migrates it
/// and is the one active member at this first start, and it writes. The same on PostgreSQL,
/// where the start takes the `hub` lease first, is in `e2e_postgres.rs`.
#[test]
fn a_hub_on_the_sqlite_database_of_the_release_before_serves_at_its_first_start() {
    if on_postgres() {
        eprintln!("skipped: the PostgreSQL form of this test is in e2e_postgres.rs");
        return;
    }
    let mut hub = Hub::new();
    let token = admin(&mut hub);
    hub.stop();
    let database = hub.data_dir().join("hub.db");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database))
                .await
                .unwrap();
            for undo in [
                openseat_store::testing_galaxies::UNDO_ON_SQLITE,
                "DROP TABLE roles",
                "DROP TABLE access_revision",
                "ALTER TABLE groups DROP COLUMN server_role",
                "DELETE FROM schema_migrations WHERE number = 39",
                "DROP TABLE hub_lock",
                "DELETE FROM schema_migrations WHERE number = 38",
                "DROP INDEX remote_instances_member",
                "DROP TABLE remote_room",
                "DROP TABLE remote_capacity",
                "DELETE FROM schema_migrations WHERE number = 37",
                "DROP TABLE remote_sweeps",
                "DELETE FROM schema_migrations WHERE number = 36",
                "DROP TABLE member_pods",
                "DROP INDEX remote_instances_ended",
                "DROP INDEX remote_instances_holder",
                "DROP TABLE remote_instances",
                "DELETE FROM schema_migrations WHERE number = 35",
                "ALTER TABLE schema_migrations DROP COLUMN release_serial",
                "DELETE FROM schema_migrations WHERE number = 34",
                "ALTER TABLE nodes DROP COLUMN drained_at",
                "DELETE FROM schema_migrations WHERE number = 33",
                "ALTER TABLE deployments DROP COLUMN notify_written",
                "DELETE FROM schema_migrations WHERE number = 32",
                "DROP TABLE notify_outbox",
                "DROP TABLE space_notify",
                "ALTER TABLE sources DROP COLUMN early_polled_at",
                "ALTER TABLE sources DROP COLUMN poll_requested_at",
                "ALTER TABLE runs DROP COLUMN hook_id",
                "DROP TABLE space_hooks",
                "DELETE FROM schema_migrations WHERE number = 31",
                "ALTER TABLE installation DROP COLUMN confirmed_by",
                "ALTER TABLE installation DROP COLUMN confirmed_at",
                "DELETE FROM schema_migrations WHERE number = 30",
                "ALTER TABLE changes DROP COLUMN note",
                "DELETE FROM schema_migrations WHERE number = 29",
                "DROP INDEX review_proofs_session_id",
                "DROP TABLE review_proofs",
                "DELETE FROM schema_migrations WHERE number = 28",
                "DROP TABLE reviews",
                "DELETE FROM schema_migrations WHERE number = 27",
                "DROP TABLE dashboard_tokens",
                "DROP TABLE dashboard_codes",
                "DELETE FROM schema_migrations WHERE number = 26",
                "DELETE FROM schema_migrations WHERE number = 25",
                "DROP TABLE cache_claims",
                "DROP TABLE old_trees",
                "DROP TABLE environment_builds",
                "DROP TABLE environment_claims",
                "DELETE FROM schema_migrations WHERE number = 24",
                "DROP TABLE bound_instances",
                "DROP TABLE placement_entries",
                "DELETE FROM schema_migrations WHERE number = 23",
                "ALTER TABLE runs DROP COLUMN has_deadline",
                "DELETE FROM schema_migrations WHERE number = 22",
                "DROP TABLE space_placement",
                "DROP TABLE node_beats",
                "DROP TABLE nodes",
                "DELETE FROM schema_migrations WHERE number = 21",
            ] {
                sqlx::query(undo).execute(&pool).await.unwrap();
            }
            let newest: i64 = sqlx::query_scalar("SELECT max(number) FROM schema_migrations")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(newest, 20, "the database of the release before");
            openseat_store::sqlite::close_test_pool(&pool).await;
        });
    let started = Instant::now();
    hub.start();
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(20), "{waited:?}");
    let listed = nodes(&hub, &token);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(text(&listed[0], "state"), "active");
    let made = hub.api(
        "POST",
        "/api/v1/users",
        Some(&token),
        Some("{\"name\":\"after-the-upgrade\",\"role\":\"viewer\"}"),
    );
    assert_eq!(made.status, 201, "{}", made.text());
}

/// The deployments of the space `space`, as the API lists them.
fn deployments(hub: &Hub, token: &str, space: &str) -> Vec<serde_json::Value> {
    let reply = hub.api(
        "GET",
        &format!("/api/v1/spaces/{space}/deployments"),
        Some(token),
        None,
    );
    if reply.status != 200 {
        return Vec::new();
    }
    reply.json()["items"].as_array().unwrap().clone()
}

/// [C120(3)] A deployment that a kill or a stop of the Hub cut has its
/// whole end after the next start, as in 5.1: the row is `failed`, its
/// log ends with the failed phase and the result, and the space's events
/// have `deployment.failed` for it. After a kill the row is failed with
/// `deploy.interrupted`: the start's join ends it in the database (on
/// PostgreSQL when it succeeds the earlier process, on SQLite always),
/// and the start writes the rest: for what the join answered, and for
/// what the logs say is still owed when that answer was lost with a
/// start that was refused after its join (C121(1)). The space deploys
/// again after.
#[test]
fn a_deployment_cut_by_a_stop_or_a_kill_has_its_event_and_the_end_of_its_log_after_the_start() {
    // A content type whose deployment runs a script of the bundle, which
    // waits here while a file exists.
    let types = types_dir::new();
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let definition = types.path().join("output-script.star");
    std::fs::copy(fixtures.join("output-type/output-script.star"), &definition).unwrap();
    std::fs::set_permissions(
        &definition,
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .unwrap();
    let mut hub = Hub::new();
    let path = hub.config_path();
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!(
            "{config}\n[content_types]\ndir = \"{}\"\n",
            types.path().display()
        ),
    )
    .unwrap();
    let token = admin(&mut hub);
    let dir = hub.dir.path().join("projects").join("slow");
    std::fs::create_dir_all(&dir).unwrap();
    let held = hub.dir.path().join("held");
    for entry in std::fs::read_dir(fixtures.join("output-script")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
        }
    }
    let extra = dir.join("extra");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::copy(
        fixtures.join("output-script/extra/index.html"),
        extra.join("index.html"),
    )
    .unwrap();
    std::fs::write(dir.join("hold.txt"), held.display().to_string()).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        "schema_version = 1\n\n[space]\nname = \"slow\"\ntype = \"output-script\"\n",
    )
    .unwrap();
    let ended = |state: &str| matches!(state, "succeeded" | "failed" | "cancelled");
    // [C121(1)] The third case: after the kill the first start joins,
    // which ends the deployment in the database, and is then refused
    // (its keys cannot be read) before its recovery. The start after it
    // writes the end all the same, once.
    for (killed, refused) in [(false, false), (true, false), (true, true)] {
        let how = match (killed, refused) {
            (false, _) => "a stop",
            (true, false) => "a kill",
            (true, true) => "a kill and a refused start",
        };
        std::fs::write(&held, "").unwrap();
        // The command that asks for the deployment is not waited for: it
        // ends when the deployment does.
        let mut asking = cli_command(&hub.dir.path().join("cli").join("admin"), &["deploy"])
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("the CLI starts");
        // The deployment reaches its run, which waits.
        let mut under_way = None;
        let deadline = Instant::now() + Duration::from_secs(60);
        while under_way.is_none() {
            assert!(
                Instant::now() < deadline,
                "the deployment did not reach its run:\n{}",
                hub.log()
            );
            std::thread::sleep(Duration::from_millis(200));
            let runs = hub.api("GET", "/api/v1/spaces/slow/runs", Some(&token), None);
            let running = runs.status == 200
                && runs.json()["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|run| run["state"] == "running"));
            if running {
                under_way = deployments(&hub, &token, "slow")
                    .into_iter()
                    .find(|row| !ended(row["state"].as_str().unwrap_or("")))
                    .map(|row| text(&row, "id"));
            }
        }
        let id = under_way.unwrap();
        if killed {
            hub.kill();
        } else {
            hub.stop();
        }
        let _ = asking.kill();
        let _ = asking.wait();
        std::fs::remove_file(&held).unwrap();
        if refused {
            // The keys are read after the join: a file in the place of
            // their directory refuses the start there.
            let keys = hub.dir.path().join("keys");
            let aside = hub.dir.path().join("keys.aside");
            std::fs::rename(&keys, &aside).unwrap();
            std::fs::write(&keys, "not a directory").unwrap();
            let before = hub.log().len();
            hub.launch();
            let status = hub
                .ended_within(Duration::from_secs(120))
                .unwrap_or_else(|| panic!("the start was not refused:\n{}", hub.log()));
            assert!(!status.success(), "{}", hub.log());
            let said = hub.log()[before..].to_owned();
            assert!(
                said.contains("cannot be used"),
                "the start was refused otherwise: {said}"
            );
            std::fs::remove_file(&keys).unwrap();
            std::fs::rename(&aside, &keys).unwrap();
        }
        hub.start();
        // The row.
        let row = hub
            .api(
                "GET",
                &format!("/api/v1/deployments/{id}"),
                Some(&token),
                None,
            )
            .json();
        assert_eq!(row["state"], "failed", "after {how}: {row}");
        let code = row["error"]["code"].as_str().unwrap_or("");
        if killed {
            assert_eq!(code, "deploy.interrupted", "after {how}: {row}");
        } else {
            // At an orderly stop the task of a deployment that waits for
            // its run may still write the end itself, as `run.failed`,
            // before the process ends. Either way the end is whole.
            assert!(
                matches!(code, "deploy.interrupted" | "run.failed"),
                "after {how}: {row}"
            );
        }
        // The log: a failed phase, and the result last.
        let log = hub
            .api(
                "GET",
                &format!("/api/v1/deployments/{id}/log"),
                Some(&token),
                None,
            )
            .text();
        let kinds: Vec<&str> = log
            .lines()
            .filter_map(|line| line.strip_prefix("event:"))
            .map(str::trim)
            .collect();
        assert_eq!(kinds.last(), Some(&"result"), "after {how}: {log}");
        assert!(
            log.contains("\"status\":\"failed\""),
            "after {how}, the log has no failed phase: {log}"
        );
        // The event.
        let events = hub
            .api("GET", "/api/v1/spaces/slow/events", Some(&token), None)
            .json();
        let said = events["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| {
                event["kind"] == "deployment.failed" && event["detail"]["deployment"] == id.as_str()
            })
            .count();
        assert_eq!(
            said, 1,
            "after {how}, not one event `deployment.failed` of {id}: {events}"
        );
        assert_eq!(
            kinds.iter().filter(|kind| **kind == "result").count(),
            1,
            "after {how}: {log}"
        );
        if refused {
            // One more start: the end is not written again.
            hub.stop();
            hub.start();
            let events = hub
                .api("GET", "/api/v1/spaces/slow/events", Some(&token), None)
                .json();
            let said = events["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| {
                    event["kind"] == "deployment.failed"
                        && event["detail"]["deployment"] == id.as_str()
                })
                .count();
            assert_eq!(said, 1, "after {how} and one more start: {events}");
        }
    }
    // The space deploys again.
    hub.cli("admin", Some(&dir), &["deploy"], None).ok();
    let last = deployments(&hub, &token, "slow");
    assert!(
        last.iter().any(|row| row["state"] == "succeeded"),
        "{last:?}"
    );
}

/// [5.2a2, C93] A second Hub started with the runtime directory of a
/// running one, so with its name on its host, refuses with
/// `node.name_taken` and names the process that holds the lock. The
/// first's row is not ended, and the first serves on.
#[test]
fn a_second_hub_with_the_runtime_directory_of_a_running_one_is_refused_with_node_name_taken() {
    let mut hub = Hub::new();
    let token = admin(&mut hub);
    let before = nodes(&hub, &token);
    let pid = before[0]["pid"].as_u64().unwrap();
    let started = Instant::now();
    let second = hub.operator(&["serve"]);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_ne!(second.code, 0, "{}", second.all());
    assert!(second.all().contains("node.name_taken"), "{}", second.all());
    assert!(
        second.all().contains(&format!("{pid}")),
        "the process that holds the lock is named: {}",
        second.all()
    );
    assert_eq!(
        steady(nodes(&hub, &token)),
        steady(before),
        "no row changed"
    );
}

/// Puts a `[node]` table with `runtime_dir` before the configuration of
/// `hub`.
fn with_runtime_dir(hub: &Hub, dir: &std::path::Path) {
    let path = hub.config_path();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!("[node]\nruntime_dir = \"{}\"\n\n{text}", dir.display()),
    )
    .unwrap();
}

/// [C116(3)] `node.runtime_dir` names the directory of the member's
/// lock. A Hub takes the lock there and nowhere else; `check` names the
/// directory; a second Hub with a data directory of its own and the same
/// `runtime_dir` is refused at once with `node.name_taken`.
#[test]
fn the_lock_is_in_the_directory_that_node_runtime_dir_names() {
    let mut hub = Hub::new();
    let place = hub.dir.path().join("of-its-own").join("lock");
    with_runtime_dir(&hub, &place);
    let _token = admin(&mut hub);
    assert!(place.join("member.lock").is_file(), "the lock is there");
    let default = hub.dir.path().join("data/run/member.lock");
    assert!(!default.exists(), "and not in the default place");
    let checked = hub.operator(&["check"]);
    assert!(
        checked.all().contains(&place.display().to_string()),
        "{}",
        checked.all()
    );
    // Another Hub, with another data directory, and the same directory
    // for its lock: the same node on the same host.
    let other = Hub::new();
    with_runtime_dir(&other, &place);
    let started = Instant::now();
    let second = other.operator(&["serve"]);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_ne!(second.code, 0, "{}", second.all());
    assert!(second.all().contains("node.name_taken"), "{}", second.all());
}

/// A bash job space, deployed with the CLI: its script writes a line to
/// `ticks` every 0.2 s until `gate` exists.
fn ticking_job(hub: &Hub, space: &str, ticks: &std::path::Path, gate: &std::path::Path) {
    let dir = hub.dir.path().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("main.sh"),
        format!(
            "#!/bin/bash\nwhile [ ! -e {gate} ]; do echo tick >> {ticks}; sleep 0.2; done\n\
             echo done\n",
            gate = gate.display(),
            ticks = ticks.display()
        ),
    )
    .unwrap();
    let init = hub.cli("admin", Some(&dir), &["init"], None);
    assert_eq!(init.code, 0, "{}", init.all());
    let deployed = hub.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
}

fn run_state(hub: &Hub, token: &str, id: &str) -> String {
    let reply = hub.api("GET", &format!("/api/v1/runs/{id}"), Some(token), None);
    reply.json()["state"].as_str().unwrap_or("").to_owned()
}

/// [5.2e2, C90, C116(2)] On SQLite the lock on the database file keeps the
/// Hub the only member and no janitor exists, so a start takes the work
/// of an earlier row whatever its node name. A container that is created
/// again with another host name, and so another default node name, must
/// not leave the runs of the Hub before it `running` for good.
#[test]
fn a_sqlite_hub_restarted_under_another_node_name_takes_back_the_run_the_earlier_one_left() {
    if on_postgres() {
        eprintln!("skipped: SQLite only: this is the SQLite Hub's own rule");
        return;
    }
    let mut hub = Hub::new();
    let path = hub.config_path();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("[node]\nname = \"first\"\n\n{text}")).unwrap();
    let token = admin(&mut hub);
    let ticks = hub.dir.path().join("ticks");
    let gate = hub.dir.path().join("gate");
    ticking_job(&hub, "ticking", &ticks, &gate);
    let reply = hub.api("POST", "/api/v1/spaces/ticking/runs", Some(&token), None);
    assert_eq!(reply.status, 202, "{}", reply.text());
    let run = reply.json()["id"].as_str().unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(60);
    while run_state(&hub, &token, &run) != "running" {
        assert!(
            Instant::now() < deadline,
            "the run never ran: {}",
            hub.log()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    // The row says `running` before the job is started. A Hub that is killed in
    // between leaves a run that is lost, and rightly so: wait for the job itself.
    while std::fs::read_to_string(&ticks).map_or(0, |text| text.lines().count()) < 3 {
        assert!(
            Instant::now() < deadline,
            "the job never ran: {}",
            hub.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    hub.kill();
    // The Hub that comes back has another node name.
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("name = \"first\"", "name = \"second\"")).unwrap();
    hub.start();
    let listed = nodes(&hub, &token);
    assert!(
        listed.iter().any(|node| text_of(node, "name") == "second"),
        "{listed:?}"
    );
    // This start looks after the run of the Hub before, whatever that
    // Hub's node name was: the job goes on (the process backend finds its
    // process), and when it ends the run ends with it. Where a start did
    // not take the run, its row stayed `running` for good.
    assert_eq!(run_state(&hub, &token, &run), "running", "{}", hub.log());
    std::fs::write(&gate, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let state = run_state(&hub, &token, &run);
        if !state.is_empty() && state != "running" {
            // The process backend of the tests cannot be sure that the job
            // of an earlier Hub finished well, and says `lost`.
            assert!(["succeeded", "lost"].contains(&state.as_str()), "{state}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the run of the Hub before is still {state:?} after its job ended: {}",
            hub.log()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn text_of(node: &serde_json::Value, key: &str) -> String {
    node[key].as_str().unwrap_or("").to_owned()
}

/// [5.2e2] A second Hub on the database file of a running Hub, with a
/// runtime directory of its own, is refused with
/// `storage.database_unavailable`, which says that another process has the
/// database: the lock on the file is the first's. (With the first's
/// runtime directory the refusal is `node.name_taken`, as tested above.)
#[test]
fn a_second_sqlite_hub_with_a_runtime_directory_of_its_own_is_refused() {
    if on_postgres() {
        eprintln!("skipped: SQLite only: this is the SQLite Hub's own rule");
        return;
    }
    let mut hub = Hub::new();
    let token = admin(&mut hub);
    let before = nodes(&hub, &token);
    with_runtime_dir(&hub, &hub.dir.path().join("second-run"));
    let started = Instant::now();
    let second = hub.operator(&["serve"]);
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_ne!(second.code, 0, "{}", second.all());
    assert!(
        second.all().contains("storage.database_unavailable"),
        "{}",
        second.all()
    );
    assert!(
        second.all().contains("another process has the database"),
        "{}",
        second.all()
    );
    assert_eq!(
        steady(nodes(&hub, &token)).len(),
        steady(before).len(),
        "no row was made"
    );
}

/// [C116(3)] A Hub that cannot make the directory of its lock, or cannot
/// lock the file, refuses to start with `node.runtime_dir`, names the
/// path, and joins nothing.
#[test]
fn a_hub_that_cannot_make_or_lock_its_runtime_directory_refuses_with_node_runtime_dir() {
    // A directory that cannot be made: its parent is a file.
    let hub = Hub::new();
    let file = hub.dir.path().join("a-file");
    std::fs::write(&file, "").unwrap();
    let place = file.join("lock");
    with_runtime_dir(&hub, &place);
    let refused = hub.operator(&["serve"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    let said = refused.all();
    assert!(said.contains("node.runtime_dir"), "{said}");
    assert!(said.contains(&place.display().to_string()), "{said}");
    assert!(
        !said.contains("storage.database_unavailable"),
        "not a code of the database: {said}"
    );
    // A lock file that cannot be opened: a directory is in its place.
    let hub = Hub::new();
    let place = hub.dir.path().join("lock");
    std::fs::create_dir_all(place.join("member.lock")).unwrap();
    with_runtime_dir(&hub, &place);
    let refused = hub.operator(&["serve"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("node.runtime_dir"),
        "{}",
        refused.all()
    );
}

/// [5.2a2, C111] A Hub stopped by the stop signal with nothing running
/// leaves its row `left` as `stopped`. Killed, it leaves its row as it
/// was, and the next start on the host succeeds that row at once:
/// `gone` with `succeeded`.
#[test]
fn a_stopped_hub_leaves_its_row_and_a_killed_one_is_succeeded_at_the_next_start() {
    let mut hub = Hub::new();
    let token = admin(&mut hub);
    let first = nodes(&hub, &token);
    hub.stop();
    let started = Instant::now();
    hub.start();
    assert!(started.elapsed() < Duration::from_secs(10));
    let listed = nodes(&hub, &token);
    assert_eq!(listed.len(), 2, "{listed:?}");
    // Those that are not ended come first.
    assert_eq!(text(&listed[0], "state"), "active");
    assert_ne!(listed[0]["id"], first[0]["id"]);
    assert_eq!(listed[1]["id"], first[0]["id"]);
    assert_eq!(text(&listed[1], "state"), "left");
    assert_eq!(text(&listed[1], "ended"), "stopped");

    let second = listed[0]["id"].clone();
    hub.kill();
    let started = Instant::now();
    hub.start();
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    let listed = nodes(&hub, &token);
    assert_eq!(listed.len(), 3, "{listed:?}");
    assert_eq!(text(&listed[0], "state"), "active");
    let killed = listed.iter().find(|node| node["id"] == second).unwrap();
    assert_eq!(text(killed, "state"), "gone", "{listed:?}");
    assert_eq!(text(killed, "ended"), "succeeded", "{listed:?}");
    assert_eq!(
        listed
            .iter()
            .filter(|node| !["gone", "left"].contains(&text(node, "state").as_str()))
            .count(),
        1,
        "{listed:?}"
    );
}

/// [5.2a2, C112] `check` run beside a serving Hub does not disturb its
/// lock: it reads the lock file and takes no lock. The Hub serves on,
/// and a start after a kill still finds the proof and takes over at
/// once.
#[test]
fn check_beside_a_serving_hub_reads_the_lock_and_does_not_disturb_it() {
    let mut hub = Hub::new();
    let token = admin(&mut hub);
    let before = nodes(&hub, &token);
    let pid = before[0]["pid"].as_u64().unwrap();
    for _ in 0..3 {
        let checked = hub.operator(&["check"]);
        let out = checked.all();
        assert!(out.contains("node: `"), "{out}");
        assert!(out.contains("runtime directory: "), "{out}");
        assert!(
            out.contains(&format!(
                "lock: last taken by the process {pid}, which lives"
            )),
            "{out}"
        );
        if on_postgres() {
            assert!(out.contains("clock: this host is"), "{out}");
            assert!(
                out.contains("a Hub started here now could join: no"),
                "{out}"
            );
        }
    }
    assert_eq!(steady(nodes(&hub, &token)), steady(before));
    hub.kill();
    let started = Instant::now();
    hub.start();
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    let listed = nodes(&hub, &token);
    assert!(
        listed.iter().any(|node| text(node, "ended") == "succeeded"),
        "{listed:?}"
    );
}

/// [C116] The start log of a Hub on the backend for testing only still
/// begins with that backend's warning: the line that says how the Hub
/// joined comes after it. The image's test reads the first line, on
/// SQLite. On PostgreSQL the lines of the database's opening are before
/// it.
#[test]
fn the_start_log_says_how_the_hub_joined_after_the_warning_of_the_testing_backend() {
    if test_backend() != TestBackend::Process {
        eprintln!("skipped: the line is about the backend for testing only");
        return;
    }
    let mut hub = Hub::new();
    let _token = admin(&mut hub);
    let log = hub.log();
    let warned = log
        .find("TESTING ONLY: content is not isolated")
        .unwrap_or_else(|| panic!("no warning in:\n{log}"));
    let joined = log
        .find("this Hub joined as a new member")
        .unwrap_or_else(|| panic!("no line of the join in:\n{log}"));
    assert!(warned < joined, "{log}");
    // On SQLite, as in the image, it is the first line. On PostgreSQL
    // the lines of the database's opening come first.
    if on_postgres() {
        return;
    }
    let first = log.lines().next().unwrap_or_default();
    assert!(
        first.contains("TESTING ONLY: content is not isolated"),
        "the first line: {first}"
    );
}

/// [5.2a2] "No new periodic write": a Hub on SQLite that is left alone
/// for a minute has one row in `nodes` that is not ended, no ended row
/// older than a day, no row in `node_beats`, and nothing of its
/// membership is written meanwhile: its row is as it was, and the
/// database's files change no more often than once in ten seconds, which
/// is what the tasks of the releases before write.
#[test]
fn a_hub_on_sqlite_left_alone_for_a_minute_writes_nothing_for_its_membership() {
    if on_postgres() {
        eprintln!("skipped: the line is about SQLite");
        return;
    }
    let mut hub = Hub::new();
    let token = admin(&mut hub);
    // What a start does is over.
    std::thread::sleep(Duration::from_secs(5));
    let database = hub.data_dir().join("openseat.db");
    let database = if database.is_file() {
        database
    } else {
        let config = std::fs::read_to_string(hub.config_path()).unwrap();
        let config = openseat_types::config::HubConfig::parse(&config).unwrap();
        openseat_types::paths::Layout::new(&config.server.data_dir, "/tmp").database()
    };
    let rows = |sql: &str| -> i64 {
        let path = database.clone();
        let sql = sql.to_owned();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    use sqlx::Connection;
                    let options = sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(&path)
                        .read_only(true);
                    let mut conn = sqlx::SqliteConnection::connect_with(&options)
                        .await
                        .unwrap();
                    let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                        .fetch_one(&mut conn)
                        .await
                        .unwrap();
                    let _ = conn.close().await;
                    n
                })
        })
        .join()
        .unwrap()
    };
    let stamp = |name: &str| {
        let mut path = database.clone().into_os_string();
        path.push(name);
        std::fs::metadata(path)
            .ok()
            .map(|meta| (meta.len(), meta.modified().unwrap()))
    };
    let before = nodes(&hub, &token);
    let mut seen = (stamp(""), stamp("-wal"));
    let mut changes = 0;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_secs(1));
        let now = (stamp(""), stamp("-wal"));
        if now != seen {
            changes += 1;
            seen = now;
        }
    }
    eprintln!("the database's files changed in {changes} of 60 seconds");
    assert!(changes <= 6, "{changes} changes in a minute");
    assert_eq!(rows("SELECT count(*) FROM node_beats"), 0);
    assert_eq!(
        rows("SELECT count(*) FROM nodes WHERE state NOT IN ('gone', 'left')"),
        1
    );
    assert_eq!(
        rows(
            "SELECT count(*) FROM nodes WHERE state IN ('gone', 'left') \
             AND ended_at < (unixepoch('now') - 86400) * 1000"
        ),
        0
    );
    assert_eq!(nodes(&hub, &token), before, "the row is as it was");
}

/// On PostgreSQL: whether the probe `probe` can take the lease `janitor`
/// beside the Hub now, which it cannot while a Hub's janitor holds it. A
/// lease the probe took is given up at once.
fn janitor_lease_is_free(hub: &Hub) -> bool {
    use openseat_store::repo::LeaseRepo;
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let store = store_of(&hub.config_path()).await;
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let taken = store
            .acquire_lease("janitor", "probe", 1_000, now)
            .await
            .unwrap();
        if taken.is_some() {
            store.release_lease("janitor", "probe", now).await.unwrap();
        }
        store.close().await;
        taken.is_some()
    })
}

/// On SQLite: how many rows the table `leases` has for `janitor`, read
/// beside the Hub, which holds the file, on a connection that only reads.
fn janitor_leases_on_sqlite(hub: &Hub) -> i64 {
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let config = openseat_types::config::HubConfig::parse(&config).unwrap();
    let path = openseat_types::paths::Layout::new(&config.server.data_dir, "/tmp").database();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use sqlx::Connection;
                let options = sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&path)
                    .read_only(true);
                let mut conn = sqlx::SqliteConnection::connect_with(&options)
                    .await
                    .unwrap();
                let n: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM leases WHERE name = 'janitor'")
                        .fetch_one(&mut conn)
                        .await
                        .unwrap();
                let _ = conn.close().await;
                n
            })
    })
    .join()
    .unwrap()
}

/// [5.2a3, C90, C106] On PostgreSQL the Hub's janitor holds the lease
/// `janitor` once its member is active. On SQLite there is no janitor:
/// the lease stays free while the Hub serves.
#[test]
fn the_janitor_holds_its_lease_on_postgres_and_never_runs_on_sqlite() {
    let mut hub = Hub::new();
    admin(&mut hub);
    if on_postgres() {
        let started = Instant::now();
        while janitor_lease_is_free(&hub) {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "no janitor holds its lease: {}",
                hub.log()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    } else {
        for _ in 0..6 {
            assert_eq!(
                janitor_leases_on_sqlite(&hub),
                0,
                "a janitor runs on SQLite"
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}
