//! A Hub on PostgreSQL (stage 5, piece 5.1-C2): the `hub` lease between
//! two Hubs and the commands that write (C44), a Hub cut off from its
//! database, a database that stops for a while, and what an instance's
//! environment holds.
//!
//! These tests need a server: `OPENSEAT_TEST_POSTGRES` names its file, as
//! for `openseat-store`'s `postgres_conformance.rs`. Without one, each
//! test writes one line naming the variable and passes; with
//! `OPENSEAT_REQUIRE_POSTGRES=1` the test
//! `a_server_is_named_when_one_is_required` fails as well.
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
fn a_server_is_named_when_one_is_required() {
    assert!(
        pg::server().is_some() || !pg::required(),
        "OPENSEAT_REQUIRE_POSTGRES=1, and OPENSEAT_TEST_POSTGRES names no server: the tests \
         of a Hub on PostgreSQL did not run"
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
    assert!(waited < Duration::from_secs(50), "{waited:?}");
    let log = second.log();
    assert!(log.contains("storage.database_in_use"), "{log}");
    assert!(log.contains("hub pid"), "the holder is named: {log}");
    // The first went on serving throughout.
    assert_eq!(ready(&first), 200);

    first.stop();
    let started = Instant::now();
    second.start();
    assert!(
        started.elapsed() < Duration::from_secs(10),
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

/// [5.1-C2] A Hub cut off from its database (packets dropped) reports not
/// ready by 20 s and exits by 30 s; a second Hub takes the lease once the
/// first's has run out, never before.
#[test]
fn a_hub_cut_off_from_its_database_stops_and_exits_and_a_second_takes_over_after() {
    let Some(server) = server("a_hub_cut_off_from_its_database") else {
        return;
    };
    let db = fresh(server);
    let proxy = Proxy::start(server);
    let mut first = hub_on(&db, proxy.port, "");
    first.start();
    assert_eq!(ready(&first), 200);

    proxy.set(HOLD);
    let cut = Instant::now();
    let mut second = hub_on(&db, server.port, "");
    second.launch();
    let not_ready = until(Duration::from_secs(25), || ready(&first) != 200)
        .expect("the first Hub reports not ready");
    assert!(not_ready <= Duration::from_secs(22), "{not_ready:?}");
    // Not ready yet, the second has not taken over.
    assert_ne!(ready(&second), 200);
    let status = first
        .ended_within(Duration::from_secs(35).saturating_sub(cut.elapsed()))
        .expect("the first Hub exits");
    let exited = cut.elapsed();
    assert!(!status.success());
    assert!(exited <= Duration::from_secs(32), "{exited:?}");
    let log = first.log();
    assert!(log.contains("storage.database_in_use"), "{log}");

    let taken = until(Duration::from_secs(30), || ready(&second) == 200)
        .map(|_| cut.elapsed())
        .expect("the second Hub takes over");
    assert!(taken >= not_ready, "{taken:?} before {not_ready:?}");
    proxy.set(PASS);
}

/// [5.1-C2] With the server stopped for a while (shorter than the 20 s a
/// Hub keeps working without its lease, and than `access.max_stale`):
/// API writes get `503` `storage.database_unavailable` with the fixed
/// message within 6 s each; `/live` and `/ready` stay `200`; once it is
/// back, a write succeeds within 10 s.
#[test]
fn a_short_stop_of_the_server_answers_writes_503_and_keeps_the_hub_ready() {
    let Some(server) = server("a_short_stop_of_the_server") else {
        return;
    };
    let db = fresh(server);
    let proxy = Proxy::start(server);
    let mut hub = hub_on(&db, proxy.port, "");
    let token = admin(&mut hub);
    let (made, _) = create_user(&hub, &token, "before");
    assert_eq!(made.status, 201, "{}", made.text());

    proxy.set(REFUSE);
    let stopped = Instant::now();
    let mut n = 0;
    while stopped.elapsed() < Duration::from_secs(12) {
        n += 1;
        let (reply, took) = create_user(&hub, &token, &format!("during-{n}"));
        assert_eq!(reply.status, 503, "{}", reply.text());
        assert_eq!(reply.json()["code"], "storage.database_unavailable");
        assert_eq!(reply.json()["message"], UNAVAILABLE);
        assert!(took <= Duration::from_secs(6), "{took:?}");
        assert_eq!(live(&hub), 200);
        assert_eq!(ready(&hub), 200);
        std::thread::sleep(Duration::from_secs(1));
    }
    let log = hub.log();
    // The cause is in the log, not in the answer (P5).
    assert!(log.contains("WARN") || log.contains("warn"), "{log}");

    proxy.set(PASS);
    let back = until(Duration::from_secs(10), || {
        create_user(&hub, &token, "after").0.status == 201
    });
    assert!(back.is_some(), "a write succeeds once the server is back");
    assert_eq!(ready(&hub), 200);
    // Each refused write wrote nothing: only the users made before and after.
    let users = hub.api("GET", "/api/v1/users", Some(&token), None);
    let names: Vec<String> = users.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(!names.iter().any(|n| n.starts_with("during-")), "{names:?}");
    assert!(names.iter().any(|n| n == "before") && names.iter().any(|n| n == "after"));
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
