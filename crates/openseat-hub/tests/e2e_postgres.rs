//! A Hub on PostgreSQL (stage 5, piece 5.1-C2): the `hub` lease between
//! two Hubs and the commands that write (C44), a Hub cut off from its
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

use common::*;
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
// The lease (C44).

/// [5.1-C2] A second Hub waits while the first runs and refuses after
/// 35 s with `storage.database_in_use`; one stopped cleanly and started
/// again starts at once.
#[test]
fn a_second_hub_waits_for_the_lease_then_refuses_and_a_clean_stop_frees_it_at_once() {
    let Some(server) = server("a_second_hub_waits_for_the_lease") else {
        return;
    };
    let db = fresh(server);
    let mut first = hub_on(&db, server.port, "");
    first.start();
    let mut second = hub_on(&db, server.port, "");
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
    assert!(log.contains("hub pid"), "the holder is named: {log}");
    // The first went on serving throughout.
    assert_eq!(ready(&first), 200);

    first.stop();
    let started = Instant::now();
    second.start();
    // Well under the 30 s a lease that was not given up would hold.
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "after a clean stop the lease is free at once: {:?}",
        started.elapsed()
    );
}

/// [5.1-C2] A Hub killed with `SIGKILL` and started again within 30 s
/// starts once the old lease has run out, and not before.
#[test]
fn a_hub_killed_and_started_again_waits_for_its_old_lease_to_run_out() {
    let Some(server) = server("a_hub_killed_and_started_again") else {
        return;
    };
    let db = fresh(server);
    let mut hub = hub_on(&db, server.port, "");
    hub.start();
    hub.kill();
    let started = Instant::now();
    hub.start();
    let waited = started.elapsed();
    // Renewed at most 10 s before the kill, for 30 s.
    assert!(waited >= Duration::from_secs(15), "{waited:?}");
    // The rest of the 30 s, and the start itself (C58(5)).
    assert!(waited < Duration::from_secs(40), "{waited:?}");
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

/// The `hub` lease as the server has it: its holder, and how long it is
/// still valid.
fn lease_of(db: &TestDatabase) -> (String, Duration) {
    on_database(db, async |store| {
        let (holder, since, _) = store.server_report().await.unwrap().lease.unwrap();
        let left = u64::try_from(30_000 - since).unwrap_or(0);
        (holder, Duration::from_millis(left))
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

/// [5.1-C2, C56] A Hub cut off from its database (packets dropped) with a
/// job running: from 20 s it starts no work and sends no write, and keeps
/// the job; `/live` and `/ready` stay `200`. A second Hub takes the lease
/// once the first's has run out by the server's clock, never before, and
/// the first leaves with `storage.database_in_use` when it next reaches
/// the database.
#[test]
fn a_hub_cut_off_keeps_its_job_writes_nothing_and_leaves_when_another_took_over() {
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
    let read = Instant::now();
    let (holder, left) = lease_of(&db);
    proxy.set(HOLD);
    let cut = Instant::now();
    let mut second = hub_on(&db, server.port, "");
    second.launch();

    // From 20 s after the cut no write of the first's is sent, nor is any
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

    // The second takes the lease once it ran out, never before.
    let mut taken = None;
    while cut.elapsed() < Duration::from_secs(80) {
        let (now, _) = lease_of(&db);
        if now != holder {
            taken = Some(read.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let taken = taken.expect("the second Hub takes the lease");
    assert!(
        taken + Duration::from_millis(500) >= left,
        "taken {taken:?} after the lease was read valid for {left:?}"
    );
    // The job kept running all along.
    let before = lines(&ticks);
    std::thread::sleep(Duration::from_secs(1));
    assert!(lines(&ticks) > before, "the job was stopped");

    // Packets flow again: the first finds the other holder and leaves.
    proxy.set(PASS);
    let status = first
        .ended_within(Duration::from_secs(20))
        .expect("the first Hub leaves");
    assert!(!status.success());
    let log = first.log();
    assert!(log.contains("storage.database_in_use"), "{log}");
    assert!(
        until(Duration::from_secs(40), || ready(&second) == 200).is_some(),
        "{}",
        second.log()
    );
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
    std::fs::write(&gate, "").unwrap();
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
