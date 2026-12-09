//! A Hub as a member of its database (stage 5, piece 5.2a2), with one
//! Hub: its row in `nodes` across starts, stops and kills, the lock in
//! its runtime directory, `admin nodes`, and `check`.
//!
//! These tests run on SQLite, and on PostgreSQL when
//! `OPENSEAT_TEST_POSTGRES` names a server. Several Hubs on one database
//! are in `e2e_postgres.rs`.

mod common;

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

/// The rows without the age of the heartbeat, which moves.
fn steady(mut rows: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    for row in &mut rows {
        if let Some(row) = row.as_object_mut() {
            row.remove("heartbeat_age_ms");
        }
    }
    rows
}

fn text(node: &serde_json::Value, key: &str) -> String {
    node[key].as_str().unwrap_or("").to_owned()
}

/// [5.2a2] A Hub with the configuration of 5.1, without `[node]`, starts
/// and is the one member; `openseat admin nodes` lists it. On SQLite its
/// name is `local`.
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
    // Without the `admin` role nothing is listed.
    assert_eq!(
        hub.api("GET", "/api/v1/admin/nodes", None, None).status,
        401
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
                    let n: i64 = sqlx::query_scalar(&sql).fetch_one(&mut conn).await.unwrap();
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
