//! A Hub on PostgreSQL (stage 5, piece 5.1-C2, and since piece 5.2a2 as
//! a member of its database): two Hubs on one database, the `hub` lease
//! of the commands that write (C44), a Hub cut off from its
//! database, a database that stops for a while, and what an instance's
//! environment holds.
//!
//! These tests need a server: `OPENSEAT_TEST_POSTGRES` names its file, as
//! for `openseat-store`'s `postgres_conformance.rs`. Without one, each
//! test writes one line naming the variable and passes, and the test
//! `a_server_is_named_unless_the_postgres_tests_are_skipped` fails unless
//! `OPENSEAT_SKIP_POSTGRES=1` says they are skipped on purpose.
//!
//! The Hubs run `openseat-hub serve` on the `process` backend, with their
//! database reached directly or through a proxy of the test's that can
//! refuse connections, as a stopped server does, or hold every packet, as
//! a network that drops them does.

mod common;
#[path = "common/types_dir.rs"]
mod types_dir;

use common::*;
use openseat_store::model::{EndedWhy, MemberState};
use openseat_store::testing_postgres::{self as pg, TestDatabase, TestServer};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

const ADMIN_PASSWORD: &str = "the administrator's long password";

/// The fixed message of `storage.database_unavailable` (P5).
const UNAVAILABLE: &str = openseat_store::repo::UNAVAILABLE_MESSAGE;

#[test]
fn a_server_is_named_unless_the_postgres_tests_are_skipped() {
    assert!(
        pg::server().is_some() || pg::skipped(),
        "OPENSEAT_TEST_POSTGRES names no server, and OPENSEAT_SKIP_POSTGRES is not 1: the \
         tests of a Hub on PostgreSQL did not run"
    );
}

/// The server, or `None` after a line that says the test did not run.
fn server(test: &str) -> Option<&'static TestServer> {
    pg::server_or_skip(test)
}

/// A role and a schema of their own.
fn fresh(server: &'static TestServer) -> TestDatabase {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(server.fresh())
            })
            .join()
            .unwrap()
    })
}

/// A Hub on the `process` backend whose `[database]` table names `db`,
/// reached at `port` on `localhost` (the server's own, or a proxy's),
/// with `more` added to the table.
fn hub_on(db: &TestDatabase, port: u16, more: &str) -> Hub {
    let hub = Hub::new();
    let path = hub.config_path();
    let text = std::fs::read_to_string(&path).unwrap();
    let base = text.split("\n[database]\n").next().unwrap().to_owned();
    let table = db.database_table_at(&hub.dir.path().join("pg-password"), "localhost", port);
    std::fs::write(&path, format!("{base}{table}{more}")).unwrap();
    hub
}

/// The status of a health address; 0 while nothing listens.
fn health(hub: &Hub, path: &str) -> u16 {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", hub.port)) else {
        return 0;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return 0;
    }
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8_lossy(&answer)
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or(0)
}

fn ready(hub: &Hub) -> u16 {
    health(hub, "/.openseat-hub/ready")
}

fn live(hub: &Hub) -> u16 {
    health(hub, "/.openseat-hub/live")
}

/// Waits up to `within` for `done`; how long it took, or `None`.
fn until(within: Duration, mut done: impl FnMut() -> bool) -> Option<Duration> {
    let started = Instant::now();
    while started.elapsed() < within {
        if done() {
            return Some(started.elapsed());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    None
}

/// An administrator signed in with the CLI; their token.
fn admin(hub: &mut Hub) -> String {
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub.token("admin")
}

/// The administrator's confirmation that a second node may join (C98).
fn confirm_several_nodes(hub: &Hub, token: &str) {
    let reply = hub.api(
        "POST",
        "/api/v1/admin/nodes/confirmation",
        Some(token),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
}

fn create_user(hub: &Hub, token: &str, name: &str) -> (Reply, Duration) {
    let started = Instant::now();
    let reply = hub.api(
        "POST",
        "/api/v1/users",
        Some(token),
        Some(&format!("{{\"name\":\"{name}\",\"role\":\"viewer\"}}")),
    );
    (reply, started.elapsed())
}

// ---------------------------------------------------------------------
// A proxy in front of the server.

const PASS: u8 = 0;
/// As a stopped server: connections are closed, new ones refused.
const REFUSE: u8 = 1;
/// As a network that drops packets: nothing passes, nothing is closed.
const HOLD: u8 = 2;

struct Proxy {
    port: u16,
    mode: Arc<AtomicU8>,
}

impl Proxy {
    fn start(to: &'static TestServer) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mode = Arc::new(AtomicU8::new(PASS));
        let shared = Arc::clone(&mode);
        let target = (to.host.clone(), to.port);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { continue };
                let mode = Arc::clone(&shared);
                let target = target.clone();
                std::thread::spawn(move || connect(client, &target, &mode));
            }
        });
        Proxy { port, mode }
    }

    fn set(&self, mode: u8) {
        self.mode.store(mode, Ordering::SeqCst);
    }
}

fn connect(client: TcpStream, target: &(String, u16), mode: &Arc<AtomicU8>) {
    // A connection made while packets are dropped waits; while the
    // server is stopped it is closed.
    loop {
        match mode.load(Ordering::SeqCst) {
            PASS => break,
            REFUSE => {
                let _ = client.shutdown(Shutdown::Both);
                return;
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    let Ok(server) = TcpStream::connect((target.0.as_str(), target.1)) else {
        return;
    };
    for stream in [&client, &server] {
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
    }
    let up = (client.try_clone().unwrap(), server.try_clone().unwrap());
    let up_mode = Arc::clone(mode);
    std::thread::spawn(move || pump(up.0, up.1, &up_mode));
    pump(server, client, mode);
}

/// Copies `from` to `to`: held while packets are dropped, ended when the
/// server stops.
fn pump(mut from: TcpStream, mut to: TcpStream, mode: &AtomicU8) {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        if mode.load(Ordering::SeqCst) == REFUSE {
            break;
        }
        let n = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        };
        while mode.load(Ordering::SeqCst) == HOLD {
            std::thread::sleep(Duration::from_millis(50));
        }
        if mode.load(Ordering::SeqCst) == REFUSE || to.write_all(&buffer[..n]).is_err() {
            break;
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

// ---------------------------------------------------------------------
// The members (piece 5.2a2), and the lease of the commands (C44).

/// Gives the Hub the node name `name`.
fn named(hub: Hub, name: &str) -> Hub {
    let path = hub.config_path();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("[node]\nname = \"{name}\"\n\n{text}")).unwrap();
    hub
}

/// The members as the database has them, the oldest first.
fn members(db: &TestDatabase) -> Vec<openseat_store::model::Member> {
    use openseat_store::repo::MemberRepo;
    on_database(db, async |store| {
        let mut rows: Vec<_> = store
            .members()
            .await
            .unwrap()
            .into_iter()
            .map(|(member, _)| member)
            .collect();
        rows.sort_by_key(|member| member.created_at);
        rows
    })
}

/// The members that are not ended.
fn live_members(db: &TestDatabase) -> Vec<openseat_store::model::Member> {
    members(db)
        .into_iter()
        .filter(|member| !member.state.is_ended())
        .collect()
}

/// Runs one statement on the database as its administrator, with `id`
/// as its parameter.
fn sql(db: &TestDatabase, statement: &str, id: &str) {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        use sqlx::Connection;
                        let mut conn = db.admin().await;
                        sqlx::query(statement)
                            .bind(id)
                            .execute(&mut conn)
                            .await
                            .unwrap();
                        let _ = conn.close().await;
                    })
            })
            .join()
            .unwrap()
    })
}

/// Ends the member `id` as the janitor ends a member whose heartbeat
/// stopped, without waiting for it: the row is `gone` (`silent`), keeps
/// its last beat, and its beat row is deleted.
fn declare_gone(db: &TestDatabase, id: &str) {
    sql(
        db,
        "UPDATE nodes SET state = 'gone', ended_why = 'silent', \
         ended_at = (extract(epoch from clock_timestamp()) * 1000)::bigint, \
         last_beat_at = (SELECT beat_at FROM node_beats WHERE node_id = $1) \
         WHERE id = $1",
        id,
    );
    sql(db, "DELETE FROM node_beats WHERE node_id = $1", id);
}

/// [5.2a2, C90] In a build without `cluster-preview`: a second Hub of
/// another name on the same database waits 35 s and stops with
/// `storage.database_in_use` naming the first; no row of it is left that
/// is not ended; the first serves throughout. After a clean stop of the
/// first the second starts at once. In a build with the feature the
/// second joins beside the first, on the first's data directory and
/// with a runtime directory of its own, as nodes of one database must
/// (piece 5.2b1).
#[test]
fn a_second_hub_of_another_name_waits_then_refuses_and_a_clean_stop_lets_it_in_at_once() {
    let Some(server) = server("a_second_hub_of_another_name_waits") else {
        return;
    };
    let db = fresh(server);
    let mut first = named(hub_on(&db, server.port, ""), "a");
    // The administrator is made before the Hub starts: `init-admin` is
    // refused while one runs.
    let token = cfg!(feature = "cluster-preview").then(|| admin(&mut first));
    if token.is_none() {
        first.start();
    }
    let mut second = named(hub_on(&db, server.port, ""), "b");
    if let Some(token) = token {
        confirm_several_nodes(&first, &token);
        let mut second = beside(second, &first);
        second.start();
        let live = live_members(&db);
        assert_eq!(live.len(), 2, "{live:?}");
        assert!(
            live.iter().all(|m| m.state == MemberState::Active),
            "{live:?}"
        );
        return;
    }
    let started = Instant::now();
    second.launch();
    let status = second
        .ended_within(Duration::from_secs(60))
        .expect("the second Hub gives up");
    let waited = started.elapsed();
    assert!(!status.success());
    assert!(waited >= Duration::from_secs(34), "{waited:?}");
    // The spec's 35 s of waiting, and the start of the process (C58(5)).
    assert!(waited < Duration::from_secs(40), "{waited:?}");
    let log = second.log();
    assert!(log.contains("storage.database_in_use"), "{log}");
    assert!(log.contains("`a`"), "the first is named: {log}");
    assert!(log.contains("pid"), "its process is named: {log}");
    // No row of the second is left that is not ended.
    let live = live_members(&db);
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!(live[0].name, "a");
    assert_eq!(live[0].state, MemberState::Active);
    // The first went on serving throughout.
    assert_eq!(ready(&first), 200);

    first.stop();
    let left = members(&db);
    assert_eq!(left[0].state, MemberState::Left, "{left:?}");
    assert_eq!(left[0].ended_why, Some(EndedWhy::Stopped), "{left:?}");
    let started = Instant::now();
    second.start();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "after a clean stop the database is free at once: {:?}",
        started.elapsed()
    );
}

/// After a start that succeeded an earlier Hub with the run `run` under
/// way: the job's process was not stopped and writes on. Where the
/// backend takes up the runs of an earlier Hub (`systemd`, `podman`), the
/// run ends `succeeded`. The `process` backend, for tests only, cannot
/// find a process of an earlier Hub and records the run `lost`, as it
/// did before this piece; the job itself goes on until the gate.
fn ends_well_where_a_start_takes_runs_up(
    hub: &Hub,
    token: &str,
    run: &str,
    ticks: &Path,
    gate: &Path,
) {
    let at = lines(ticks);
    assert!(
        until(Duration::from_secs(10), || lines(ticks) > at).is_some(),
        "the job was stopped by the start: {}",
        hub.log()
    );
    open_gate(gate, ticks);
    if test_backend() == TestBackend::Process {
        return;
    }
    assert!(
        until(Duration::from_secs(60), || run_state(hub, token, run)
            == "succeeded")
        .is_some(),
        "the run is {}: {}",
        run_state(hub, token, run),
        hub.log()
    );
}

/// [5.2a2, C93] A Hub killed with `SIGKILL` and started again within the
/// boot is `active` within 10 s, without waiting for anyone: the lock in
/// its runtime directory proves that the earlier process has ended. The
/// earlier row is `gone` with `succeeded`; the job that ran goes on
/// writing lines throughout and ends `succeeded`. Killed, a Hub leaves
/// its row as it was. (Until piece 5.2a2 the start waited for the old
/// `hub` lease to run out.)
#[test]
fn a_hub_killed_and_started_again_succeeds_its_earlier_row_within_ten_seconds() {
    let Some(server) = server("a_hub_killed_and_started_again") else {
        return;
    };
    let db = fresh(server);
    let mut hub = hub_on(&db, server.port, "");
    let token = admin(&mut hub);
    let ticks = hub.dir.path().join("ticks");
    let gate = hub.dir.path().join("gate");
    ticking_job(&hub, "ticking", &ticks, &gate);
    let run = run_job(&hub, &token, "ticking");
    assert!(
        until(Duration::from_secs(60), || lines(&ticks) > 0).is_some(),
        "the job runs"
    );
    let before = live_members(&db);
    assert_eq!(before.len(), 1, "{before:?}");
    hub.kill();
    // Killed, it leaves its row as it was.
    assert_eq!(live_members(&db), before);
    let at_kill = lines(&ticks);
    let started = Instant::now();
    hub.start();
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    let rows = members(&db);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].id, before[0].id);
    assert_eq!(rows[0].state, MemberState::Gone, "{rows:?}");
    assert_eq!(rows[0].ended_why, Some(EndedWhy::Succeeded), "{rows:?}");
    assert_eq!(rows[1].state, MemberState::Active, "{rows:?}");
    assert_eq!(rows[1].name, rows[0].name);
    // The job wrote lines throughout.
    assert!(lines(&ticks) > at_kill, "the job was stopped");
    ends_well_where_a_start_takes_runs_up(&hub, &token, &run, &ticks, &gate);
}

/// [5.2a2, C111] A Hub stopped by the stop signal with a job running
/// leaves its row `left` as `stopped_running`; with nothing running, as
/// `stopped`. Started again after either stop, it succeeds the row at
/// once and the job ends `succeeded`.
#[test]
fn a_stopped_hub_leaves_its_row_as_stopped_or_stopped_running_and_the_next_start_takes_over() {
    let Some(server) = server("a_stopped_hub_leaves_its_row") else {
        return;
    };
    let db = fresh(server);
    let mut hub = hub_on(&db, server.port, "");
    let token = admin(&mut hub);
    // Nothing runs.
    hub.stop();
    let rows = members(&db);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].state, MemberState::Left, "{rows:?}");
    assert_eq!(rows[0].ended_why, Some(EndedWhy::Stopped), "{rows:?}");
    let started = Instant::now();
    hub.start();
    assert!(started.elapsed() < Duration::from_secs(10));

    // A job runs.
    let ticks = hub.dir.path().join("ticks");
    let gate = hub.dir.path().join("gate");
    ticking_job(&hub, "ticking", &ticks, &gate);
    let run = run_job(&hub, &token, "ticking");
    assert!(
        until(Duration::from_secs(60), || lines(&ticks) > 0).is_some(),
        "the job runs"
    );
    hub.stop();
    let rows = members(&db);
    let last = rows.last().unwrap().clone();
    assert_eq!(last.state, MemberState::Left, "{rows:?}");
    assert_eq!(last.ended_why, Some(EndedWhy::StoppedRunning), "{rows:?}");
    let at_stop = lines(&ticks);
    let started = Instant::now();
    hub.start();
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    let rows = members(&db);
    let earlier = rows.iter().find(|m| m.id == last.id).unwrap();
    assert_eq!(earlier.state, MemberState::Gone, "{rows:?}");
    assert_eq!(earlier.ended_why, Some(EndedWhy::Succeeded), "{rows:?}");
    assert_eq!(live_members(&db).len(), 1, "{rows:?}");
    assert!(lines(&ticks) > at_stop, "the job was stopped");
    ends_well_where_a_start_takes_runs_up(&hub, &token, &run, &ticks, &gate);
}

/// Runs the statements of `script` on the database as its administrator.
fn as_administrator(db: &TestDatabase, script: &str) {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        use sqlx::Connection;
                        let mut conn = db.admin().await;
                        sqlx::raw_sql(script).execute(&mut conn).await.unwrap();
                        let _ = conn.close().await;
                    })
            })
            .join()
            .unwrap()
    })
}

/// The number of the schema's newest migration.
fn schema_version(db: &TestDatabase) -> i64 {
    on_database(db, async |store| {
        store.schema_version_in_database().await.unwrap().unwrap()
    })
}

/// Undoes the migrations of stage 5.2, newest first: the confirmation
/// (30), the note of a change (29), the proofs of reviews (27), the reviews (26), the dashboard's
/// tokens (25), the claims and old
/// trees (24), the tables of placement (23), the flag of a run's deadline
/// (22) and the members' tables (21). The schema is as the release before
/// left it, at migration 20.
fn back_to_the_release_before(db: &TestDatabase) {
    as_administrator(
        db,
        "ALTER TABLE schema_migrations DROP COLUMN release_serial;
         DELETE FROM schema_migrations WHERE number = 34;
         ALTER TABLE nodes DROP COLUMN drained_at;
         DELETE FROM schema_migrations WHERE number = 33;
         ALTER TABLE deployments DROP COLUMN notify_written;
         DELETE FROM schema_migrations WHERE number = 32;
         DROP TABLE notify_outbox;
         DROP TABLE space_notify;
         ALTER TABLE sources DROP COLUMN early_polled_at;
         ALTER TABLE sources DROP COLUMN poll_requested_at;
         ALTER TABLE runs DROP COLUMN hook_id;
         DROP TABLE space_hooks;
         DELETE FROM schema_migrations WHERE number = 31;
         ALTER TABLE installation DROP COLUMN confirmed_by;
         ALTER TABLE installation DROP COLUMN confirmed_at;
         DELETE FROM schema_migrations WHERE number = 30;
         ALTER TABLE changes DROP COLUMN note;
         DELETE FROM schema_migrations WHERE number = 29;
         DROP INDEX review_proofs_session_id;
         DROP TABLE review_proofs;
         DELETE FROM schema_migrations WHERE number = 28;
         DROP TABLE reviews;
         DELETE FROM schema_migrations WHERE number = 27;
         DROP TABLE dashboard_tokens;
         DROP TABLE dashboard_codes;
         DELETE FROM schema_migrations WHERE number = 26;
         DELETE FROM schema_migrations WHERE number = 25;
         DROP TABLE cache_claims;
         DROP TABLE old_trees;
         DROP TABLE environment_builds;
         DROP TABLE environment_claims;
         DELETE FROM schema_migrations WHERE number = 24;
         DROP TABLE bound_instances;
         DROP TABLE placement_entries;
         DELETE FROM schema_migrations WHERE number = 23;
         ALTER TABLE runs DROP COLUMN has_deadline;
         DELETE FROM schema_migrations WHERE number = 22;
         DROP TABLE space_placement;
         DROP TABLE node_beats;
         DROP TABLE nodes;
         DELETE FROM schema_migrations WHERE number = 21;",
    );
    assert_eq!(schema_version(db), 20, "the schema of the release before");
}

/// [C120(1)] The first start after an upgrade serves. A Hub on a schema
/// of the release before, at migration 20, takes the `hub` lease as that
/// release did, migrates, gives the lease up and joins: it answers at
/// this first start, as the one active member, and it writes. (Until the
/// fix round C120 the release of the lease shut the store the Hub then
/// joined through, and only the second start served.)
#[test]
fn a_hub_on_the_schema_of_the_release_before_serves_at_its_first_start() {
    let Some(server) = server("a_hub_on_the_schema_of_the_release_before") else {
        return;
    };
    let db = fresh(server);
    let mut hub = hub_on(&db, server.port, "");
    let token = admin(&mut hub);
    hub.stop();
    back_to_the_release_before(&db);
    let started = Instant::now();
    hub.start();
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(20), "{waited:?}");
    let rows = members(&db);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].state, MemberState::Active, "{rows:?}");
    let (made, _) = create_user(&hub, &token, "after-the-upgrade");
    assert_eq!(made.status, 201, "{}", made.text());
    let log = hub.log();
    assert!(!log.contains("could not join"), "{log}");
}

/// [C120(1)] The same start while a Hub of the release before still
/// holds the `hub` lease: the start waits until the lease has run out,
/// migrates nothing before, and then serves at this first start.
#[test]
fn a_start_on_the_schema_of_the_release_before_waits_for_its_hub_s_lease_and_then_serves() {
    let Some(server) = server("a_start_on_the_schema_of_the_release_before_waits") else {
        return;
    };
    let db = fresh(server);
    let mut hub = hub_on(&db, server.port, "");
    let token = admin(&mut hub);
    hub.stop();
    back_to_the_release_before(&db);
    // A Hub of the release before, killed: its lease lives for 12 s more.
    on_database(&db, async |store| {
        let lease = store
            .hold_hub(
                "a hub of the release before",
                openseat_store::LeaseTiming {
                    ttl: Duration::from_secs(12),
                    writes_for: Duration::from_secs(8),
                    answer_within: Duration::from_secs(6),
                },
            )
            .await
            .unwrap();
        drop(lease);
    });
    let started = Instant::now();
    hub.launch();
    // While the lease is valid nothing is migrated and nothing listens.
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(ready(&hub), 0, "it serves beside the lease");
    assert_eq!(
        schema_version(&db),
        20,
        "the schema was migrated under another's lease"
    );
    assert!(
        until(Duration::from_secs(60), || ready(&hub) == 200).is_some(),
        "the Hub did not serve at its first start:\n{}",
        hub.log()
    );
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(8), "{waited:?}");
    let rows = members(&db);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].state, MemberState::Active, "{rows:?}");
    let (made, _) = create_user(&hub, &token, "after-the-upgrade");
    assert_eq!(made.status, 201, "{}", made.text());
    let log = hub.log();
    assert!(log.contains("a hub of the release before"), "{log}");
    assert!(!log.contains("could not join"), "{log}");
}

/// Gives `hub` the keys directory of `of`, as the nodes of a cluster
/// share one.
fn with_keys_of(hub: Hub, of: &Hub) -> Hub {
    let keys = |hub: &Hub| {
        let text = std::fs::read_to_string(hub.config_path()).unwrap();
        let line = text
            .lines()
            .find(|line| line.starts_with("keys_dir = "))
            .expect("the configuration names the keys")
            .to_owned();
        (text, line)
    };
    let (text, mine) = keys(&hub);
    let (_, theirs) = keys(of);
    std::fs::write(hub.config_path(), text.replace(&mine, &theirs)).unwrap();
    hub
}

/// Makes `hub` a node beside `of`, as the nodes of a cluster are: the
/// keys directory and the data directory of `of`, and a directory of its
/// own for its lock (`node.runtime_dir`, C116(3)). A node whose data
/// directory is not the one the other members use, or whose runtime
/// directory is inside a data directory that nodes share, is refused
/// with `node.filesystem` (piece 5.2b1). The Hub must have been
/// [`named`].
fn beside(hub: Hub, of: &Hub) -> Hub {
    let hub = with_keys_of(hub, of);
    let line = |hub: &Hub| {
        std::fs::read_to_string(hub.config_path())
            .unwrap()
            .lines()
            .find(|line| line.starts_with("data_dir = "))
            .expect("the configuration names the data directory")
            .to_owned()
    };
    let (mine, theirs) = (line(&hub), line(of));
    own_runtime_dir(&hub);
    let text = std::fs::read_to_string(hub.config_path()).unwrap();
    std::fs::write(hub.config_path(), text.replace(&mine, &theirs)).unwrap();
    hub
}

/// Gives a [`named`] Hub a directory of its own for its lock.
fn own_runtime_dir(hub: &Hub) {
    let text = std::fs::read_to_string(hub.config_path()).unwrap();
    assert!(text.starts_with("[node]\n"), "the Hub was named");
    let own = hub.dir.path().join("own-run");
    std::fs::write(
        hub.config_path(),
        text.replacen(
            "[node]\n",
            &format!("[node]\nruntime_dir = \"{}\"\n", own.display()),
            1,
        ),
    )
    .unwrap();
}

/// Whether the Hubs of this build admit several members; if not, one
/// line says that `test` is skipped.
fn several_members(test: &str) -> bool {
    if !cfg!(feature = "cluster-preview") {
        eprintln!(
            "skipped: {test}: this build admits one member (C90); a build with the feature \
             `cluster-preview` runs it"
        );
    }
    cfg!(feature = "cluster-preview")
}

/// [5.2a2] Three nodes on one database all become `active`, and
/// `openseat admin nodes` lists them from each. The nodes share one data
/// directory, and each has a directory of its own for its lock: since
/// piece 5.2b1 a node with a data directory of its own is refused, and
/// each node is seen by another before it is active (C104).
#[test]
fn three_nodes_on_one_database_are_all_active_and_each_lists_the_three() {
    let test = "three_nodes_on_one_database_are_all_active";
    let Some(server) = server(test) else {
        return;
    };
    if !several_members(test) {
        return;
    }
    let db = fresh(server);
    let mut a = named(hub_on(&db, server.port, ""), "a");
    own_runtime_dir(&a);
    let token = admin(&mut a);
    confirm_several_nodes(&a, &token);
    let mut b = beside(named(hub_on(&db, server.port, ""), "b"), &a);
    let mut c = beside(named(hub_on(&db, server.port, ""), "c"), &a);
    b.start();
    c.start();
    let live = live_members(&db);
    assert_eq!(live.len(), 3, "{live:?}");
    assert!(
        live.iter().all(|m| m.state == MemberState::Active),
        "{live:?}"
    );
    for (hub, name) in [(&a, "a"), (&b, "b"), (&c, "c")] {
        let reply = hub.api("GET", "/api/v1/admin/nodes", Some(&token), None);
        assert_eq!(reply.status, 200, "{name}: {}", reply.text());
        let listed = reply.json()["nodes"].as_array().unwrap().clone();
        let names: Vec<&str> = listed
            .iter()
            .map(|node| node["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["a", "b", "c"], "{name}");
        for node in &listed {
            assert_eq!(node["state"], "active", "{name}: {node}");
            assert_eq!(
                node["this"].as_bool().unwrap_or(false),
                node["name"] == name,
                "{name}: {node}"
            );
            assert!(node["heartbeat_age_ms"].as_u64().unwrap() < 15_000);
        }
        assert_eq!(ready(hub), 200);
    }
    let shown = a.cli("admin", None, &["admin", "nodes"], None).ok();
    for line in ["a *", "b ", "c "] {
        assert!(shown.stdout.contains(line), "{}", shown.all());
    }
    // One stops: the others go on, and list it as it left.
    b.stop();
    let live = live_members(&db);
    assert_eq!(live.len(), 2, "{live:?}");
    assert_eq!(ready(&a), 200);
    assert_eq!(ready(&c), 200);
}

/// [5.2a2, C106] A Hub started with a name whose fresh row carries
/// another boot identifier cannot know whether that process lives: it
/// waits, and joins once the row is `gone`, which its own joining
/// declares when the row's heartbeat is older than `cluster.node_timeout`.
#[test]
fn a_hub_whose_name_has_a_fresh_row_of_another_boot_waits_and_joins_once_the_row_is_gone() {
    let test = "a_hub_whose_name_has_a_fresh_row_of_another_boot";
    let Some(server) = server(test) else {
        return;
    };
    if !several_members(test) {
        return;
    }
    let db = fresh(server);
    let mut first = named(hub_on(&db, server.port, ""), "x");
    first.start();
    let before = live_members(&db);
    assert_eq!(before.len(), 1, "{before:?}");
    // As if the first ran on a host of another boot.
    sql(
        &db,
        "UPDATE nodes SET boot_id = 'another-boot' WHERE id = $1",
        before[0].id.as_str(),
    );
    let mut second = named(hub_on(&db, server.port, ""), "x");
    second.launch();
    std::thread::sleep(Duration::from_secs(8));
    assert!(
        second.ended_within(Duration::from_millis(10)).is_none(),
        "the second waits: {}",
        second.log()
    );
    assert_eq!(live_members(&db).len(), 1, "the second has no row yet");
    assert_ne!(ready(&second), 200);
    // The first's heartbeat stops.
    first.kill();
    let killed = Instant::now();
    let joined = until(Duration::from_secs(60), || ready(&second) == 200);
    assert!(joined.is_some(), "{}", second.log());
    assert!(
        killed.elapsed() >= Duration::from_secs(20),
        "it joined while the row's heartbeat was fresh: {:?}",
        killed.elapsed()
    );
    let rows = members(&db);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].state, MemberState::Gone, "{rows:?}");
    assert_eq!(rows[0].ended_why, Some(EndedWhy::Silent), "{rows:?}");
    assert_eq!(rows[1].state, MemberState::Active, "{rows:?}");
}

/// [5.1-C2] `rotate-keys` and `init-admin` while a Hub runs on the same
/// database are refused with `storage.database_in_use`, and nothing is
/// resealed; once it has stopped, `rotate-keys` runs.
#[test]
fn rotate_keys_and_init_admin_are_refused_while_a_hub_runs() {
    let Some(server) = server("rotate_keys_and_init_admin_are_refused") else {
        return;
    };
    let db = fresh(server);
    let mut hub = hub_on(&db, server.port, "");
    hub.operator(&["init-admin"]).ok();
    hub.start();
    let keys = |hub: &Hub| {
        let text = std::fs::read_to_string(hub.config_path()).unwrap();
        let config = openseat_types::config::HubConfig::parse(&text).unwrap();
        std::fs::read_dir(&config.server.keys_dir).unwrap().count()
    };
    let before = keys(&hub);
    for args in [&["rotate-keys"][..], &["init-admin"]] {
        let refused = hub.operator(args);
        assert_ne!(refused.code, 0, "{args:?}: {}", refused.all());
        assert!(
            refused.all().contains("storage.database_in_use"),
            "{args:?}: {}",
            refused.all()
        );
    }
    assert_eq!(keys(&hub), before, "nothing was resealed");
    hub.stop();
    let rotated = hub.operator(&["rotate-keys"]).ok();
    assert!(rotated.stdout.contains("Added key"), "{}", rotated.all());
}

/// `[cluster]` with `run_grace = "2m"`, the shortest: the wait of a
/// node that went silent is then 160 s (C95).
const SHORT_GRACE: &str = "\n[cluster]\nrun_grace = \"2m\"\n";

/// How many keys the keys directory of `hub` holds.
fn keys_of(hub: &Hub) -> usize {
    let text = std::fs::read_to_string(hub.config_path()).unwrap();
    let config = openseat_types::config::HubConfig::parse(&text).unwrap();
    std::fs::read_dir(&config.server.keys_dir).unwrap().count()
}

/// [5.2a3, C106, C111] `rotate-keys` 2 s after the one node's orderly
/// stop with a job running runs, and names on its standard error the run
/// it leaves running. After a kill of the Hub, once its heartbeat is
/// older than `cluster.node_timeout`, it is refused with
/// `storage.database_in_use`, the node's name and the time left, and
/// writes nothing.
#[test]
fn rotate_keys_runs_after_an_orderly_stop_and_waits_for_a_killed_hub() {
    let Some(server) = server("rotate_keys_runs_after_an_orderly_stop") else {
        return;
    };
    let db = fresh(server);
    let mut hub = named(hub_on(&db, server.port, SHORT_GRACE), "a");
    let token = admin(&mut hub);
    let ticks = hub.dir.path().join("ticks");
    let gate = hub.dir.path().join("gate");
    ticking_job(&hub, "ticking", &ticks, &gate);
    let run = run_job(&hub, &token, "ticking");
    assert!(
        until(Duration::from_secs(60), || lines(&ticks) > 0).is_some(),
        "the job runs"
    );
    hub.stop();
    std::thread::sleep(Duration::from_secs(2));
    let rotated = hub.operator(&["rotate-keys"]).ok();
    assert!(rotated.stdout.contains("Added key"), "{}", rotated.all());
    assert!(
        rotated.stderr.contains(&run) && rotated.stderr.contains("`a`"),
        "the run left running is named: {}",
        rotated.all()
    );

    hub.start();
    hub.kill();
    let killed = live_members(&db);
    assert_eq!(killed.len(), 1, "{killed:?}");
    assert!(
        until(Duration::from_secs(60), || beat_age(
            &db,
            killed[0].id.as_str()
        ) > Duration::from_secs(31))
        .is_some(),
        "the heartbeat grows old"
    );
    let before = keys_of(&hub);
    let refused = hub.operator(&["rotate-keys"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    let said = refused.all();
    assert!(said.contains("storage.database_in_use"), "{said}");
    assert!(
        said.contains("`a`") && said.contains("s more must pass"),
        "{said}"
    );
    assert_eq!(keys_of(&hub), before, "nothing was resealed");
    open_gate(&gate, &ticks);
}

/// [5.2a3, C95, C106] A node cut off from the database that still
/// serves: about 40 s after the cut `rotate-keys`, run from beside it
/// straight at the server, is refused with `storage.database_in_use`,
/// the node's name and the time left, and declares the node gone; once
/// the wait of `run_grace = "2m"` has passed since the node's last
/// heartbeat, it runs. Nothing is resealed before.
#[test]
fn rotate_keys_waits_for_a_node_cut_off_and_runs_once_the_wait_has_passed() {
    let Some(server) = server("rotate_keys_waits_for_a_node_cut_off") else {
        return;
    };
    let db = fresh(server);
    let proxy = Proxy::start(server);
    let mut first = named(hub_on(&db, proxy.port, SHORT_GRACE), "a");
    admin(&mut first);
    let id = live_members(&db)[0].id.clone();
    let operator = with_keys_of(named(hub_on(&db, server.port, SHORT_GRACE), "b"), &first);
    std::fs::create_dir_all(operator.data_dir()).unwrap();

    proxy.set(HOLD);
    std::thread::sleep(Duration::from_secs(40));
    assert_eq!(live(&first), 200, "the cut-off node still serves");
    // Read before the command, which declares the silent node gone and
    // so deletes its heartbeat.
    let age = beat_age(&db, id.as_str());
    let read = Instant::now();
    let before = keys_of(&first);
    let refused = operator.operator(&["rotate-keys"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    let said = refused.all();
    assert!(said.contains("storage.database_in_use"), "{said}");
    assert!(
        said.contains("`a`") && said.contains("s more must pass"),
        "{said}"
    );
    assert_eq!(keys_of(&first), before, "nothing was resealed");
    let rows = members(&db);
    assert_eq!(rows[0].state, MemberState::Gone, "{rows:?}");

    // The wait: 120 s + 10 s + 30 s after the last heartbeat.
    let wait = Duration::from_secs(160);
    std::thread::sleep((wait + Duration::from_secs(1)).saturating_sub(age + read.elapsed()));
    let rotated = operator.operator(&["rotate-keys"]).ok();
    assert!(rotated.stdout.contains("Added key"), "{}", rotated.all());
    assert_eq!(keys_of(&first), before + 1);
    proxy.set(PASS);
}

// ---------------------------------------------------------------------
// A database out of reach.

// A job, and the database as the tests read it.

/// A bash job space, deployed with the CLI: its script writes a line to
/// `ticks` every 0.2 s until `gate` exists.
fn ticking_job(hub: &Hub, space: &str, ticks: &Path, gate: &Path) {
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
    deploy(hub, &dir);
}

fn deploy(hub: &Hub, dir_or_space: &Path) {
    let ran = hub.cli("admin", Some(dir_or_space), &["deploy"], None);
    assert_eq!(ran.code, 0, "the deployment failed:\n{}", ran.all());
}

/// Asks for a run of `space`; its id.
fn run_job(hub: &Hub, token: &str, space: &str) -> String {
    let reply = hub.api(
        "POST",
        &format!("/api/v1/spaces/{space}/runs"),
        Some(token),
        None,
    );
    assert_eq!(reply.status, 202, "{}", reply.text());
    reply.json()["id"].as_str().unwrap().to_owned()
}

fn run_state(hub: &Hub, token: &str, id: &str) -> String {
    let reply = hub.api("GET", &format!("/api/v1/runs/{id}"), Some(token), None);
    reply.json()["state"].as_str().unwrap_or("").to_owned()
}

fn lines(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
}

/// Lets the ticking job end, and waits until it has: its loop sees the
/// gate within 0.2 s. A test that removed its directory first would
/// leave the loop running for ever.
fn open_gate(gate: &Path, ticks: &Path) {
    std::fs::write(gate, "").unwrap();
    let mut at = lines(ticks);
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(500));
        let now = lines(ticks);
        if now == at {
            return;
        }
        at = now;
    }
    panic!("the job goes on writing after its gate was opened");
}

/// Runs `work` on the database of `db`, beside the Hubs, on a store of
/// its own that only reads.
fn on_database<T: Send>(
    db: &TestDatabase,
    work: impl AsyncFnOnce(&openseat_store::postgres::PgStore) -> T + Send,
) -> T {
    let settings = db.settings();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let store = openseat_store::postgres::PgStore::open_with(
                            &settings,
                            0,
                            openseat_store::postgres::Migrations::None,
                        )
                        .await
                        .unwrap();
                        let done = work(&store).await;
                        store.close().await;
                        done
                    })
            })
            .join()
            .unwrap()
    })
}

/// How many runs the space `space` has, read from the database.
fn runs_of(db: &TestDatabase, space: &str) -> usize {
    use openseat_store::repo::{RunRepo, SpaceRepo};
    let space = space.to_owned();
    on_database(db, async move |store| {
        let space = store.space_by_name(&space).await.unwrap().unwrap();
        store.list_runs(space.id, None, 100).await.unwrap().len()
    })
}

/// [5.2a2, C56] A Hub cut off from its database (packets dropped) with a
/// job running: from 20 s it starts no work and sends no write, and keeps
/// the job; `/live` and `/ready` stay `200`. Reconnected before it was
/// declared gone, it carries on as the same member. (Until piece 5.2a2 a
/// second Hub took the `hub` lease meanwhile and the first left; a member
/// is ended by the janitor of another member or by its successor.)
#[test]
fn a_hub_cut_off_keeps_its_job_writes_nothing_and_carries_on_as_the_same_member() {
    let Some(server) = server("a_hub_cut_off_keeps_its_job") else {
        return;
    };
    let db = fresh(server);
    let proxy = Proxy::start(server);
    let mut first = hub_on(&db, proxy.port, "");
    let token = admin(&mut first);
    let ticks = first.dir.path().join("ticks");
    let gate = first.dir.path().join("gate");
    ticking_job(&first, "ticking", &ticks, &gate);
    run_job(&first, &token, "ticking");
    assert!(
        until(Duration::from_secs(60), || lines(&ticks) > 0).is_some(),
        "the job runs"
    );
    let before = live_members(&db);
    assert_eq!(before.len(), 1, "{before:?}");
    proxy.set(HOLD);

    // From 20 s after the cut no write of the Hub's is sent, nor is any
    // work started: a write and a run asked for now never land.
    std::thread::sleep(Duration::from_secs(21));
    let (late_user, took) = create_user(&first, &token, "late");
    assert_ne!(late_user.status, 201, "{}", late_user.text());
    // No call waits longer than the client's limit, 35 s, which is one
    // deadline over the wait for a connection, the transaction and its
    // one reconnect (C58(5)); the HTTP round trip adds under a second.
    assert!(took <= Duration::from_secs(36), "{took:?}");
    let late_run = first.api("POST", "/api/v1/spaces/ticking/runs", Some(&token), None);
    assert_ne!(late_run.status, 202, "{}", late_run.text());
    assert_eq!(live(&first), 200);
    assert_eq!(ready(&first), 200);
    // The job kept running all along.
    let at = lines(&ticks);
    std::thread::sleep(Duration::from_secs(1));
    assert!(lines(&ticks) > at, "the job was stopped");

    // Packets flow again: nobody declared it gone, so it is the same
    // member, and it works again.
    proxy.set(PASS);
    assert!(
        until(Duration::from_secs(30), || {
            create_user(&first, &token, "after").0.status == 201
        })
        .is_some(),
        "{}",
        first.log()
    );
    assert_eq!(live_members(&db), before, "it is the same member");
    assert_eq!(members(&db).len(), 1);
    assert_eq!(ready(&first), 200);
    // Nothing the Hub was asked after its deadline was written.
    let users = on_database(&db, async |store| {
        use openseat_store::repo::UserRepo;
        store.user_by_name("late").await.unwrap()
    });
    assert!(users.is_none(), "a write of the cut-off Hub landed");
    assert_eq!(
        runs_of(&db, "ticking"),
        1,
        "a run was started after the cut"
    );
    open_gate(&gate, &ticks);
}

/// How old the heartbeat of the member `id` is, by the database's clock.
fn beat_age(db: &TestDatabase, id: &str) -> Duration {
    let id = id.to_owned();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        use sqlx::Connection;
                        let mut conn = db.admin().await;
                        let (age,): (i64,) = sqlx::query_as(
                            "SELECT (extract(epoch from clock_timestamp()) * 1000)::bigint \
                             - beat_at FROM node_beats WHERE node_id = $1",
                        )
                        .bind(&id)
                        .fetch_one(&mut conn)
                        .await
                        .unwrap();
                        let _ = conn.close().await;
                        Duration::from_millis(u64::try_from(age).unwrap_or(0))
                    })
            })
            .join()
            .unwrap()
    })
}

/// [5.2a2, C90, C116(6)] The hard rule with a first Hub that lives but is
/// silent, in a build without `cluster-preview`. The first is cut off
/// from the database with a job running. A second Hub gets in only once
/// the first's heartbeat is `cluster.node_timeout` old by the database's
/// clock, never before; it ends the first's row as `gone`. The first,
/// when it reaches the database again, finds that it may not rejoin and
/// leaves with `storage.database_in_use`. Nothing the first was asked
/// after its deadline was written.
#[test]
fn a_hub_that_lives_but_is_silent_is_taken_over_only_once_its_hold_ran_out_and_then_leaves() {
    let test = "a_hub_that_lives_but_is_silent";
    let Some(server) = server(test) else {
        return;
    };
    if cfg!(feature = "cluster-preview") {
        eprintln!(
            "skipped: {test}: a build with the feature `cluster-preview` admits a second \
             member beside the first"
        );
        return;
    }
    const NODE_TIMEOUT: Duration = Duration::from_secs(30);
    let db = fresh(server);
    let proxy = Proxy::start(server);
    let mut first = named(hub_on(&db, proxy.port, ""), "a");
    let token = admin(&mut first);
    let ticks = first.dir.path().join("ticks");
    let gate = first.dir.path().join("gate");
    ticking_job(&first, "ticking", &ticks, &gate);
    run_job(&first, &token, "ticking");
    assert!(
        until(Duration::from_secs(60), || lines(&ticks) > 0).is_some(),
        "the job runs"
    );
    let before = live_members(&db);
    assert_eq!(before.len(), 1, "{before:?}");
    let earlier = before[0].id.clone();
    // The packets stop. The last heartbeat that arrived is read after
    // that: how long the first's hold still lasts by the server's clock.
    proxy.set(HOLD);
    let cut = Instant::now();
    std::thread::sleep(Duration::from_millis(500));
    let read = Instant::now();
    let left = NODE_TIMEOUT.saturating_sub(beat_age(&db, earlier.as_str()));
    let mut second = with_keys_of(named(hub_on(&db, server.port, ""), "b"), &first);
    second.launch();

    // From 20 s after the cut no write of the first's is sent, nor is any
    // work started.
    std::thread::sleep(Duration::from_secs(21).saturating_sub(cut.elapsed()));
    let (late_user, took) = create_user(&first, &token, "late");
    assert_ne!(late_user.status, 201, "{}", late_user.text());
    assert!(took <= Duration::from_secs(36), "{took:?}");
    let late_run = first.api("POST", "/api/v1/spaces/ticking/runs", Some(&token), None);
    assert_ne!(late_run.status, 202, "{}", late_run.text());
    assert_eq!(live(&first), 200);
    assert_eq!(ready(&first), 200);

    // The second gets in once the hold ran out, never before.
    let mut taken = None;
    while cut.elapsed() < Duration::from_secs(80) {
        if members(&db).iter().any(|m| m.id != earlier) {
            taken = Some(read.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let taken = taken.unwrap_or_else(|| panic!("the second Hub never joined: {}", second.log()));
    assert!(
        taken + Duration::from_millis(500) >= left,
        "the second joined {taken:?} after the first's hold was read to last {left:?}"
    );
    let rows = members(&db);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].id, earlier);
    assert_eq!(rows[0].state, MemberState::Gone, "{rows:?}");
    assert_eq!(rows[0].ended_why, Some(EndedWhy::Silent), "{rows:?}");
    // The job kept running all along.
    let at = lines(&ticks);
    std::thread::sleep(Duration::from_secs(1));
    assert!(lines(&ticks) > at, "the job was stopped");

    // Packets flow again: the first may not rejoin beside the second,
    // and leaves.
    proxy.set(PASS);
    let status = first
        .ended_within(Duration::from_secs(30))
        .expect("the first Hub leaves");
    assert!(!status.success());
    let log = first.log();
    assert!(log.contains("storage.database_in_use"), "{log}");
    assert!(
        until(Duration::from_secs(40), || ready(&second) == 200).is_some(),
        "{}",
        second.log()
    );
    let live_now = live_members(&db);
    assert_eq!(live_now.len(), 1, "one member serves: {live_now:?}");
    assert_eq!(live_now[0].name, "b");
    // Nothing the first was asked after its deadline was written.
    let users = on_database(&db, async |store| {
        use openseat_store::repo::UserRepo;
        store.user_by_name("late").await.unwrap()
    });
    assert!(users.is_none(), "a write of the cut-off Hub landed");
    assert_eq!(
        runs_of(&db, "ticking"),
        1,
        "a run was started after the cut"
    );
    open_gate(&gate, &ticks);
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// The unfinished deployments, read from the database.
fn unfinished_deployments(db: &TestDatabase) -> Vec<openseat_store::model::Deployment> {
    use openseat_store::repo::DeploymentRepo;
    on_database(db, async |store| {
        store.list_unfinished_deployments().await.unwrap()
    })
}

/// [5.2a2, C92, C116(1)] A deployment under way when its Hub is cut off,
/// declared gone and reconnected. The Hub rejoins as a new member; the
/// task of the earlier member can write no end. The deployment is ended
/// as failed with `deploy.interrupted` all the same, still naming the
/// earlier member, and its space is deployed again at once, without a
/// restart of the Hub.
#[test]
fn a_deployment_under_way_at_a_rejoin_ends_interrupted_and_its_space_deploys_again() {
    use openseat_store::model::DeploymentState;
    let Some(server) = server("a_deployment_under_way_at_a_rejoin") else {
        return;
    };
    let db = fresh(server);
    let proxy = Proxy::start(server);
    // A content type whose deployment runs a script of the bundle, which
    // waits here while a file exists.
    let types = types_dir::new();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let definition = types.path().join("output-script.star");
    std::fs::copy(fixtures.join("output-type/output-script.star"), &definition).unwrap();
    std::fs::set_permissions(
        &definition,
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .unwrap();
    let mut hub = hub_on(
        &db,
        proxy.port,
        &format!("\n[content_types]\ndir = \"{}\"\n", types.path().display()),
    );
    let token = admin(&mut hub);
    let dir = hub.dir.path().join("projects").join("slow");
    std::fs::create_dir_all(&dir).unwrap();
    let held = hub.dir.path().join("held");
    std::fs::write(&held, "").unwrap();
    copy_tree(&fixtures.join("output-script"), &dir);
    std::fs::write(dir.join("hold.txt"), held.display().to_string()).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        "schema_version = 1\n\n[space]\nname = \"slow\"\ntype = \"output-script\"\n",
    )
    .unwrap();
    // The deployment starts and waits in its run. The command that asked
    // for it is not waited for: it ends when the deployment does.
    let mut asking = cli_command(&hub.dir.path().join("cli").join("admin"), &["deploy"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("the CLI starts");
    assert!(
        until(Duration::from_secs(60), || {
            unfinished_deployments(&db).len() == 1 && runs_of(&db, "slow") == 1
        })
        .is_some(),
        "the deployment reaches its run: {:?}\n{}",
        unfinished_deployments(&db),
        hub.log()
    );
    let before = live_members(&db);
    assert_eq!(before.len(), 1, "{before:?}");
    let earlier = before[0].id.clone();
    let under_way = unfinished_deployments(&db);
    assert_eq!(under_way.len(), 1, "{under_way:?}");
    assert_eq!(under_way[0].node_id, earlier.as_str());
    let deployment = under_way[0].id;

    // Cut off, declared gone as the janitor of another member does, and
    // reconnected: the Hub rejoins as a new member.
    proxy.set(HOLD);
    std::thread::sleep(Duration::from_secs(40));
    declare_gone(&db, earlier.as_str());
    proxy.set(PASS);
    assert!(
        until(Duration::from_secs(60), || {
            live_members(&db)
                .iter()
                .any(|m| m.id != earlier && m.state == MemberState::Active)
        })
        .is_some(),
        "{}",
        hub.log()
    );
    // The earlier member's deployment is ended, by the member the Hub is
    // now; the row still names the member that drove it.
    assert!(
        until(Duration::from_secs(30), || unfinished_deployments(&db)
            .is_empty())
        .is_some(),
        "the deployment stays unfinished: {:?}\n{}",
        unfinished_deployments(&db),
        hub.log()
    );
    let row = on_database(&db, async move |store| {
        use openseat_store::repo::DeploymentRepo;
        store.deployment(deployment).await.unwrap().unwrap()
    });
    assert_eq!(row.state, DeploymentState::Failed, "{row:?}");
    assert_eq!(
        row.error_code,
        Some(openseat_types::error::ErrorCode::DeployInterrupted),
        "{row:?}"
    );
    assert_eq!(row.node_id, earlier.as_str(), "{row:?}");
    assert!(row.finished_at.is_some(), "{row:?}");
    let _ = asking.wait();

    // The space is free: the next deployment is taken and succeeds.
    std::fs::remove_file(&held).unwrap();
    assert!(
        until(Duration::from_secs(30), || {
            create_user(&hub, &token, "after").0.status == 201
        })
        .is_some(),
        "{}",
        hub.log()
    );
    deploy(&hub, &dir);
    assert!(unfinished_deployments(&db).is_empty());
}

/// [5.2d1b, C129(1)] A job that runs when its Hub, alone on its
/// database, is cut off, declared gone and reconnected. The Hub rejoins
/// as a new member and takes the run back: the run's row names the new
/// member while the run goes on. When the job ends, the run is recorded
/// as succeeded, once, and its output is published. Before the
/// take-back was built the run stayed `running` until the Hub was
/// started again, with no end and no output.
#[test]
fn a_run_under_way_at_a_rejoin_is_taken_back_and_ends_with_its_output() {
    use openseat_store::repo::{RunRepo, SpaceRepo};
    use openseat_types::api::runs::RunState;
    let Some(server) = server("a_run_under_way_at_a_rejoin") else {
        return;
    };
    let db = fresh(server);
    let proxy = Proxy::start(server);
    let types = types_dir::new();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let definition = types.path().join("output-script.star");
    std::fs::copy(fixtures.join("output-type/output-script.star"), &definition).unwrap();
    std::fs::set_permissions(
        &definition,
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .unwrap();
    let mut hub = hub_on(
        &db,
        proxy.port,
        &format!("\n[content_types]\ndir = \"{}\"\n", types.path().display()),
    );
    let token = admin(&mut hub);
    let dir = hub.dir.path().join("projects").join("pages");
    std::fs::create_dir_all(&dir).unwrap();
    // The run waits while this file exists; the deployment's own run
    // finds none.
    let held = hub.dir.path().join("held");
    copy_tree(&fixtures.join("output-script"), &dir);
    std::fs::write(dir.join("hold.txt"), held.display().to_string()).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        "schema_version = 1\n\n[space]\nname = \"pages\"\ntype = \"output-script\"\n",
    )
    .unwrap();
    deploy(&hub, &dir);
    let rows = |db: &TestDatabase| {
        on_database(db, async |store| {
            let space = store.space_by_name("pages").await.unwrap().unwrap();
            let current = store.current_output(space.id, "").await.unwrap();
            (
                store.list_runs(space.id, None, 100).await.unwrap(),
                current.map(|output| output.run_id.to_string()),
            )
        })
    };
    let (first_runs, first_output) = rows(&db);
    assert_eq!(first_runs.len(), 1, "{first_runs:?}");
    assert!(first_output.is_some());

    std::fs::write(&held, "").unwrap();
    let run = run_job(&hub, &token, "pages");
    let row_of = |db: &TestDatabase| {
        rows(db)
            .0
            .into_iter()
            .find(|row| row.id.to_string() == run)
            .unwrap()
    };
    assert!(
        until(Duration::from_secs(30), || row_of(&db).state
            == RunState::Running)
        .is_some(),
        "{}",
        hub.log()
    );
    let before = live_members(&db);
    assert_eq!(before.len(), 1, "{before:?}");
    let earlier = before[0].id.clone();
    assert_eq!(row_of(&db).node_id, earlier.as_str());

    // Cut off, declared gone as a command that tries the lease ends a
    // silent member, and reconnected: the Hub rejoins as a new member.
    proxy.set(HOLD);
    std::thread::sleep(Duration::from_secs(40));
    declare_gone(&db, earlier.as_str());
    proxy.set(PASS);
    assert!(
        until(Duration::from_secs(60), || {
            live_members(&db)
                .iter()
                .any(|m| m.id != earlier && m.state == MemberState::Active)
        })
        .is_some(),
        "{}",
        hub.log()
    );
    let now = live_members(&db)[0].id.clone();
    // The run was taken back before the new member was active: it goes
    // on, and its row names the member the Hub is now.
    let taken = row_of(&db);
    assert_eq!(taken.state, RunState::Running, "{taken:?}\n{}", hub.log());
    assert_eq!(taken.node_id, now.as_str(), "{taken:?}\n{}", hub.log());

    // The job ends: the run is recorded once, and its output is what
    // the space serves.
    std::fs::remove_file(&held).unwrap();
    assert!(
        until(Duration::from_secs(60), || row_of(&db).state.is_terminal()).is_some(),
        "the run stays unfinished: {:?}\n{}",
        row_of(&db),
        hub.log()
    );
    let ended = row_of(&db);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}\n{}", hub.log());
    assert_eq!(ended.node_id, now.as_str(), "{ended:?}");
    assert!(
        until(Duration::from_secs(30), || rows(&db).1.as_deref()
            == Some(run.as_str()))
        .is_some(),
        "the run's output is not published: {:?}\n{}",
        rows(&db).1,
        hub.log()
    );
    let (runs, _) = rows(&db);
    assert_eq!(runs.len(), 2, "no further run: {runs:?}");
    // The space takes a further run: nothing of the first is left that
    // holds it.
    let again = run_job(&hub, &token, "pages");
    assert!(
        until(Duration::from_secs(60), || {
            rows(&db)
                .0
                .iter()
                .any(|row| row.id.to_string() == again && row.state == RunState::Succeeded)
        })
        .is_some(),
        "{}",
        hub.log()
    );
}

/// [5.2a2, C92] A Hub cut off for 40 s, declared gone meanwhile, and
/// reconnected: it rejoins as a new member, and `/ready` never answers
/// `503` between the reconnection and its new row being `active`. (With
/// one Hub there is no other member whose janitor declares it gone: the
/// test ends the row as a janitor does.)
#[test]
fn a_hub_declared_gone_while_cut_off_rejoins_and_is_ready_throughout() {
    let Some(server) = server("a_hub_declared_gone_while_cut_off") else {
        return;
    };
    let db = fresh(server);
    let proxy = Proxy::start(server);
    let mut hub = hub_on(&db, proxy.port, "");
    let token = admin(&mut hub);
    let before = live_members(&db);
    assert_eq!(before.len(), 1, "{before:?}");
    proxy.set(HOLD);
    std::thread::sleep(Duration::from_secs(40));
    assert_eq!(ready(&hub), 200);
    declare_gone(&db, before[0].id.as_str());
    proxy.set(PASS);
    let mut answers = Vec::new();
    let rejoined = until(Duration::from_secs(60), || {
        answers.push(ready(&hub));
        live_members(&db)
            .iter()
            .any(|m| m.id != before[0].id && m.state == MemberState::Active)
    });
    assert!(rejoined.is_some(), "{}", hub.log());
    assert!(
        answers.iter().all(|status| *status == 200),
        "the answers of /ready across the rejoin: {answers:?}"
    );
    let rows = members(&db);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].ended_why, Some(EndedWhy::Silent));
    // The new member works.
    assert!(
        until(Duration::from_secs(30), || {
            create_user(&hub, &token, "after").0.status == 201
        })
        .is_some(),
        "{}",
        hub.log()
    );
    assert_eq!(ready(&hub), 200);
}

/// [C120(2)] A rejoin that cannot become active for 25 s, longer than
/// the 20 s a member may write for after a heartbeat, becomes active
/// once it can: the heartbeat of the new member is sent while the rejoin
/// waits. `/ready` stays `200`, and afterwards the Hub writes. (Until the
/// fix round C120 the rejoin ran inside the one task that sends the
/// heartbeat: after 20 s the new member's handle sent no write, the
/// activation among them, and nothing but a restart ended that.)
///
/// The activation is held in the database: a trigger of the test refuses
/// it, as a lock that is not granted in time, while the test's gate has a
/// row.
#[test]
fn a_rejoin_that_cannot_become_active_for_25_s_becomes_active_once_it_can() {
    let Some(server) = server("a_rejoin_that_cannot_become_active_for_25_s") else {
        return;
    };
    let db = fresh(server);
    let mut hub = hub_on(&db, server.port, "");
    let token = admin(&mut hub);
    let before = live_members(&db);
    assert_eq!(before.len(), 1, "{before:?}");
    as_administrator(
        &db,
        &format!(
            "CREATE TABLE activation_gate (held boolean NOT NULL);
             GRANT SELECT ON activation_gate TO \"{}\";
             CREATE FUNCTION hold_activation() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF NEW.state = 'active' AND OLD.state = 'joining'
                    AND EXISTS (SELECT 1 FROM activation_gate) THEN
                     RAISE EXCEPTION 'the test holds the activation' USING ERRCODE = '55P03';
                 END IF;
                 RETURN NEW;
             END $$;
             CREATE TRIGGER hold_activation BEFORE UPDATE ON nodes
                 FOR EACH ROW EXECUTE FUNCTION hold_activation();
             INSERT INTO activation_gate VALUES (true);",
            db.role
        ),
    );
    declare_gone(&db, before[0].id.as_str());
    let joined_again = until(Duration::from_secs(30), || {
        live_members(&db).iter().any(|m| m.id != before[0].id)
    });
    assert!(joined_again.is_some(), "{}", hub.log());
    // Longer than a member may write for after one heartbeat.
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(25) {
        assert_eq!(ready(&hub), 200, "{}", hub.log());
        std::thread::sleep(Duration::from_secs(1));
    }
    let waiting = live_members(&db);
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].state, MemberState::Joining, "{waiting:?}");
    as_administrator(&db, "DELETE FROM activation_gate;");
    let active = until(Duration::from_secs(30), || {
        live_members(&db)
            .iter()
            .any(|m| m.id == waiting[0].id && m.state == MemberState::Active)
    });
    assert!(active.is_some(), "{}", hub.log());
    assert!(
        until(Duration::from_secs(30), || {
            create_user(&hub, &token, "after").0.status == 201
        })
        .is_some(),
        "{}",
        hub.log()
    );
    assert_eq!(ready(&hub), 200);
    // One rejoin: the earlier row and the new one.
    let rows = members(&db);
    assert_eq!(rows.len(), 2, "{rows:?}");
}

/// What a 60-second loss of the database must leave as it was, under
/// load: writes answer `503` `storage.database_unavailable` with the fixed
/// message, none waits longer than `limit`; `/live` and `/ready` stay
/// `200`; a running job ends `succeeded` after the database is back; then
/// a write succeeds within 10 s, a deployment succeeds, and no row was
/// written twice.
fn sixty_seconds_without_the_database(name: &str, mode: u8, limit: Duration) {
    let Some(server) = server(name) else {
        return;
    };
    let db = fresh(server);
    let proxy = Proxy::start(server);
    let mut hub = hub_on(&db, proxy.port, "");
    let token = admin(&mut hub);
    let (made, _) = create_user(&hub, &token, "before");
    assert_eq!(made.status, 201, "{}", made.text());
    let ticks = hub.dir.path().join("ticks");
    let gate = hub.dir.path().join("gate");
    ticking_job(&hub, "ticking", &ticks, &gate);
    let run = run_job(&hub, &token, "ticking");
    assert!(
        until(Duration::from_secs(60), || lines(&ticks) > 0).is_some(),
        "the job runs"
    );

    proxy.set(mode);
    let stopped = Instant::now();
    let mut n = 0;
    let mut refused = 0;
    while stopped.elapsed() < Duration::from_secs(60) {
        n += 1;
        let (reply, took) = create_user(&hub, &token, &format!("during-{n}"));
        assert!(took <= limit, "a call waited {took:?}");
        if reply.status != 201 {
            assert_eq!(reply.status, 503, "{}", reply.text());
            assert_eq!(reply.json()["code"], "storage.database_unavailable");
            assert_eq!(reply.json()["message"], UNAVAILABLE);
            refused += 1;
        }
        assert_eq!(live(&hub), 200);
        assert_eq!(ready(&hub), 200);
        // The job writes throughout, and ends while the database is away.
        if stopped.elapsed() > Duration::from_secs(40) && !gate.exists() {
            std::fs::write(&gate, "").unwrap();
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    assert!(refused > 0, "no write was refused");
    let ticked = lines(&ticks);
    assert!(
        ticked > 100,
        "the job did not write throughout: {ticked} lines"
    );

    proxy.set(PASS);
    let back = until(Duration::from_secs(10), || {
        create_user(&hub, &token, "after").0.status == 201
    });
    assert!(
        back.is_some(),
        "a write succeeds within 10 s:\n{}",
        hub.log()
    );
    assert!(
        until(Duration::from_secs(60), || run_state(&hub, &token, &run)
            == "succeeded")
        .is_some(),
        "the run ends succeeded once the database is back: {}",
        run_state(&hub, &token, &run)
    );
    assert_eq!(ready(&hub), 200);
    deploy(&hub, &hub.dir.path().join("projects").join("ticking"));
    // No row twice: one user of each name asked for, one run, two
    // deployments.
    let users = hub.api("GET", "/api/v1/users", Some(&token), None);
    let names: Vec<String> = users.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["name"].as_str().unwrap().to_owned())
        .collect();
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "{names:?}");
    assert!(names.iter().any(|n| n == "before") && names.iter().any(|n| n == "after"));
    assert_eq!(runs_of(&db, "ticking"), 1);
    let deployments = hub.api(
        "GET",
        "/api/v1/spaces/ticking/deployments",
        Some(&token),
        None,
    );
    let states: Vec<String> = deployments.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["state"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(states, ["succeeded", "succeeded"], "{states:?}");
}

/// [5.1-C2, C56] The server stopped for 60 seconds under load.
#[test]
fn sixty_seconds_with_the_server_stopped_cost_no_job_and_no_row_twice() {
    sixty_seconds_without_the_database(
        "sixty_seconds_with_the_server_stopped",
        REFUSE,
        Duration::from_secs(6),
    );
}

/// [5.1-C2, C56] The same with every packet to and from the server
/// dropped for 60 seconds: no call waits longer than the client's limit,
/// 35 s over the whole call (C58(5)), and the HTTP round trip.
#[test]
fn sixty_seconds_of_dropped_packets_cost_no_job_and_no_row_twice() {
    sixty_seconds_without_the_database(
        "sixty_seconds_of_dropped_packets",
        HOLD,
        Duration::from_secs(36),
    );
}

/// [5.1-C2] With the server stopped for longer than `access.max_stale`
/// (here 5 s): requests that need authorisation get `503`, `/ready`
/// answers `503`; once it is back, `/ready` is `200` within 10 s.
#[test]
fn a_stop_longer_than_max_stale_makes_the_hub_not_ready_until_it_is_back() {
    let Some(server) = server("a_stop_longer_than_max_stale") else {
        return;
    };
    let db = fresh(server);
    let proxy = Proxy::start(server);
    let mut hub = hub_on(&db, proxy.port, "");
    let path = hub.config_path();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!("{text}\n[access]\ncache_ttl = \"2s\"\nmax_stale = \"5s\"\n"),
    )
    .unwrap();
    let token = admin(&mut hub);

    proxy.set(REFUSE);
    let not_ready = until(Duration::from_secs(15), || ready(&hub) == 503);
    assert!(not_ready.is_some(), "/ready turns 503");
    let me = hub.api("GET", "/api/v1/users/me", Some(&token), None);
    assert_eq!(me.status, 503, "{}", me.text());
    assert_eq!(live(&hub), 200);

    proxy.set(PASS);
    let back = until(Duration::from_secs(10), || ready(&hub) == 200);
    assert!(back.is_some(), "/ready is 200 again within 10 s");
}

// ---------------------------------------------------------------------
// What an instance sees.

/// The environment of each process whose command line names `dir`.
fn environments_below(dir: &Path) -> Vec<Vec<(String, String)>> {
    let mut found = Vec::new();
    let pattern = format!("{}/", dir.display());
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let path = entry.path();
        let Ok(cmdline) = std::fs::read(path.join("cmdline")) else {
            continue;
        };
        if !String::from_utf8_lossy(&cmdline).contains(&pattern) {
            continue;
        }
        let Ok(environ) = std::fs::read(path.join("environ")) else {
            continue;
        };
        found.push(
            environ
                .split(|b| *b == 0)
                .filter(|v| !v.is_empty())
                .map(|v| {
                    let text = String::from_utf8_lossy(v);
                    let (name, value) = text.split_once('=').unwrap_or((&text, ""));
                    (name.to_owned(), value.to_owned())
                })
                .collect(),
        );
    }
    found
}

/// [5.1-C2] An instance's environment holds no `PG*` variable and no
/// `database.*` value, on the `process` backend.
#[test]
fn an_instance_s_environment_holds_nothing_of_the_database() {
    let Some(server) = server("an_instance_s_environment_holds_nothing_of_the_database") else {
        return;
    };
    let db = fresh(server);
    let mut hub = hub_on(&db, server.port, "");
    admin(&mut hub);
    let dir = project(&hub, "fastapi", "envcheck");
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    hub.cli("admin", Some(&dir), &["deploy"], None).ok();
    let token = hub.token("admin");
    let bearer = format!("Bearer {token}");
    let served = hub.space(
        "envcheck",
        "GET",
        "/",
        &[("Authorization", bearer.as_str())],
    );
    assert_eq!(served.status, 200, "{}", served.text());

    let password = std::fs::read_to_string(hub.dir.path().join("pg-password")).unwrap();
    let environments = environments_below(&hub.dir.path().join("data"));
    assert!(!environments.is_empty(), "an instance runs");
    for environment in environments {
        for (name, value) in &environment {
            assert!(!name.starts_with("PG"), "{name}");
            for held in [password.as_str(), &db.role, &db.schema, pg::DATABASE] {
                assert!(!value.contains(held), "{name} holds a database value");
            }
        }
    }
}
