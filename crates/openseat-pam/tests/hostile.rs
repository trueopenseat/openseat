//! `openseat-pam` against hostile and broken callers, without PAM and
//! without a host's accounts: connections are served in this process,
//! over socket pairs, with PAM and the account database replaced by fakes
//! (`pam::Pam`, `checks::Directory`). The real PAM and the real units are
//! tested on a host by `tests/host_pam.rs`.
//!
//! Times are the real ones: every refusal is written `REFUSAL_AFTER` (4
//! seconds) after the request was read, so these tests take a few seconds
//! each and run their cases side by side.
#![cfg(target_os = "linux")]

use openseat_pam::answer::{REFUSAL_AFTER, Timing};
use openseat_pam::checks::{Directory, Entry};
use openseat_pam::config::Config;
use openseat_pam::lock::Locks;
use openseat_pam::log::{Event, Log, Record};
use openseat_pam::pam::{Pam, PamResult};
use openseat_pam::{Setup, serve, serve_as};
use openseat_types::pam_protocol::{
    Account, Answer, Group, Request, decode_answer, encode_request, limits,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const HUB_UID: u32 = 990;
const PASSWORD: &str = "Correct-Horse-1";

/// An account database in memory.
#[derive(Default)]
struct Accounts {
    users: HashMap<String, Entry>,
    /// The first name of each id, as `getpwuid` gives it.
    by_uid: HashMap<u32, String>,
    groups: HashMap<String, Vec<u32>>,
    names: HashMap<u32, String>,
}

impl Accounts {
    fn add(&mut self, name: &str, uid: u32, shell: &str, groups: &[(u32, &str)]) {
        self.users.insert(
            name.to_owned(),
            Entry {
                name: name.to_owned(),
                uid,
                gid: uid,
                shell: PathBuf::from(shell),
            },
        );
        self.by_uid.entry(uid).or_insert_with(|| name.to_owned());
        self.names.insert(uid, name.to_owned());
        let mut ids = vec![uid];
        for (gid, group) in groups {
            ids.push(*gid);
            self.names.insert(*gid, (*group).to_owned());
        }
        self.groups.insert(name.to_owned(), ids);
    }

    /// The accounts of the host tests, and the Hub's user.
    fn standard() -> Self {
        let mut a = Self::default();
        a.add("openseat", HUB_UID, "/usr/sbin/nologin", &[]);
        a.add(
            "member",
            1001,
            "/bin/bash",
            &[(3000, "analysts"), (3001, "docker")],
        );
        a.add("outsider", 1002, "/bin/bash", &[]);
        a.add("nologin", 1003, "/usr/sbin/nologin", &[(3000, "analysts")]);
        a.add("falseshell", 1004, "/bin/false", &[(3000, "analysts")]);
        a.add("system", 990 - 1, "/bin/bash", &[(3000, "analysts")]);
        a.add("homed", 60001, "/bin/bash", &[(3000, "analysts")]);
        a.add("dynamic", 61184, "/bin/bash", &[(3000, "analysts")]);
        a.add("nobody2", 65534, "/bin/bash", &[(3000, "analysts")]);
        a.add("directory", 200_000, "/bin/bash", &[(3000, "analysts")]);
        a.add("zero", 0, "/bin/bash", &[(3000, "analysts")]);
        a.add("many", 1005, "/bin/bash", &[(3000, "analysts")]);
        let many: Vec<u32> = (0..1025).map(|i| 5000 + i).collect();
        a.groups.insert("many".to_owned(), many);
        a.names.insert(5000, "analysts".to_owned());
        a.add("nameless", 1006, "/bin/bash", &[(3000, "analysts")]);
        a.groups.get_mut("nameless").unwrap().push(7777);
        // Members of the administrators' groups, all in analysts.
        for (name, uid, gid, group) in [
            ("sudoer", 1020, 27, "sudo"),
            ("wheeler", 1021, 10, "wheel"),
            ("logreader", 1022, 4, "adm"),
            ("admin1", 1023, 120, "admin"),
            ("rootgroup", 1024, 0, "root"),
        ] {
            a.add(name, uid, "/bin/bash", &[(3000, "analysts"), (gid, group)]);
        }
        // An administrators' group as the primary group.
        a.add("primarywheel", 1025, "/bin/bash", &[(3000, "analysts")]);
        a.users.get_mut("primarywheel").unwrap().gid = 10;
        a.groups.get_mut("primarywheel").unwrap()[0] = 10;
        // Groups whose names cannot be sent.
        a.add(
            "oddgroups",
            1026,
            "/bin/bash",
            &[
                (3000, "analysts"),
                (3100, "bad\nname"),
                (3101, "esc\u{1b}[31m"),
            ],
        );
        a
    }
}

impl Directory for Accounts {
    fn user(&self, name: &str) -> std::io::Result<Option<Entry>> {
        if name == "broken" {
            return Err(std::io::Error::other("the directory is down"));
        }
        Ok(self.users.get(name).cloned())
    }

    fn user_by_uid(&self, uid: u32) -> std::io::Result<Option<Entry>> {
        Ok(self
            .by_uid
            .get(&uid)
            .and_then(|name| self.users.get(name))
            .cloned())
    }

    fn group_ids(&self, name: &str, _gid: u32) -> std::io::Result<Vec<u32>> {
        Ok(self.groups.get(name).cloned().unwrap_or_default())
    }

    fn group_name(&self, gid: u32) -> std::io::Result<Option<String>> {
        Ok(self.names.get(&gid).cloned())
    }
}

/// What PAM was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Call {
    service: String,
    user: String,
    rhost: String,
    right_password: bool,
}

/// PAM in memory: the right password is `PASSWORD`; some accounts fail
/// the account check, and one turns into another account.
#[derive(Default)]
struct FakePam {
    calls: Mutex<Vec<Call>>,
    delay: Duration,
    /// Why the service's file is refused, if it is.
    unready: Option<String>,
}

impl Pam for FakePam {
    fn ready(&self, _service: &str) -> Result<(), String> {
        match &self.unready {
            Some(why) => Err(why.clone()),
            None => Ok(()),
        }
    }

    fn check(&self, service: &str, user: &str, password: &[u8], rhost: &str) -> PamResult {
        std::thread::sleep(self.delay);
        let right = password == PASSWORD.as_bytes();
        self.calls.lock().unwrap().push(Call {
            service: service.to_owned(),
            user: user.to_owned(),
            rhost: rhost.to_owned(),
            right_password: right,
        });
        if !right {
            return PamResult::Failure {
                step: "pam_authenticate",
                code: "AuthenticationError".to_owned(),
            };
        }
        match user {
            "expired" => PamResult::Failure {
                step: "pam_acct_mgmt",
                code: "AccountExpired".to_owned(),
            },
            "must-change" => PamResult::Failure {
                step: "pam_acct_mgmt",
                code: "NewAuthTokRequired".to_owned(),
            },
            "turncoat" => PamResult::Success {
                user: Some("outsider".to_owned()),
            },
            "lost" => PamResult::Success { user: None },
            "aliased" => PamResult::Success {
                user: Some("alias".to_owned()),
            },
            _ => PamResult::Success {
                user: Some(user.to_owned()),
            },
        }
    }
}

struct World {
    config: Config,
    accounts: Accounts,
    pam: FakePam,
    log: Log,
    records: std::sync::Arc<Mutex<Vec<Record>>>,
    timing: Timing,
    locks: Locks,
    _lock_dir: tempfile::TempDir,
}

impl World {
    fn new(config: Config) -> Self {
        let (log, records) = Log::memory();
        let mut accounts = Accounts::standard();
        for (name, uid) in [
            ("expired", 1010),
            ("must-change", 1011),
            ("turncoat", 1012),
            ("lost", 1013),
            ("aliased", 1014),
        ] {
            accounts.add(name, uid, "/bin/bash", &[(3000, "analysts")]);
        }
        // Another name of the id of `aliased`.
        accounts.add("alias", 1014, "/bin/bash", &[(3000, "analysts")]);
        let lock_dir = tempfile::tempdir().unwrap();
        let locks = Locks::open(lock_dir.path(), rustix::process::getuid().as_raw()).unwrap();
        Self {
            config,
            accounts,
            pam: FakePam::default(),
            log,
            records,
            timing: Timing {
                watchdog: None,
                ..Timing::default()
            },
            locks,
            _lock_dir: lock_dir,
        }
    }

    fn standard() -> Self {
        Self::new(Config {
            allowed_groups: vec!["analysts".to_owned()],
            ..Config::default()
        })
    }

    fn setup(&self) -> Setup<'_> {
        Setup {
            config: &self.config,
            pam: &self.pam,
            directory: &self.accounts,
            locks: &self.locks,
            timing: self.timing,
            log: &self.log,
        }
    }

    /// Sends bytes as the caller `caller`, closes its writing side if
    /// `close`, and reads to the end. Returns what came back and how long
    /// after the last byte was sent.
    fn exchange(&self, caller: u32, bytes: &[u8], close: bool) -> (Vec<u8>, Duration) {
        let (mut client, server) = UnixStream::pair().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| serve_as(server, caller, &self.setup()));
            // The server may close before everything is written.
            let _ = client.write_all(bytes);
            let sent = Instant::now();
            if close {
                let _ = client.shutdown(std::net::Shutdown::Write);
            }
            let mut answer = Vec::new();
            let _ = client.read_to_end(&mut answer);
            (answer, sent.elapsed())
        })
    }

    fn ask(&self, user: &str, password: &str) -> (Option<Answer>, Duration) {
        let mut bytes = Vec::new();
        encode_request(
            &Request::Authenticate {
                user,
                password: password.as_bytes(),
                client_addr: "192.0.2.7",
            },
            &mut bytes,
        )
        .unwrap();
        let (answer, took) = self.exchange(HUB_UID, &bytes, false);
        let answer = (!answer.is_empty()).then(|| decode_answer(&answer).unwrap());
        (answer, took)
    }

    fn records_of(&self, event: Event) -> Vec<Record> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.event == event)
            .cloned()
            .collect()
    }

    fn log_text(&self) -> String {
        self.records
            .lock()
            .unwrap()
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn authenticate(user: &str, password: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    encode_request(
        &Request::Authenticate {
            user,
            password: password.as_bytes(),
            client_addr: "192.0.2.7",
        },
        &mut bytes,
    )
    .unwrap();
    bytes
}

fn assert_refused_at_the_fixed_time(case: &str, answer: Option<Answer>, took: Duration) {
    assert_eq!(answer, Some(Answer::Refused), "{case}");
    let margin = Duration::from_millis(200);
    assert!(
        took >= REFUSAL_AFTER - margin && took <= REFUSAL_AFTER + margin,
        "{case}: refused after {took:?}, not at {REFUSAL_AFTER:?} ± {margin:?}"
    );
}

#[test]
fn a_member_with_the_right_password_is_accepted_after_half_a_second() {
    let world = World::standard();
    let (answer, took) = world.ask("member", PASSWORD);
    assert_eq!(
        answer,
        Some(Answer::Accepted(Account {
            uid: 1001,
            gid: 1001,
            name: "member".to_owned(),
            groups: vec![
                Group {
                    gid: 1001,
                    name: "member".to_owned()
                },
                Group {
                    gid: 3000,
                    name: "analysts".to_owned()
                },
                Group {
                    gid: 3001,
                    name: "docker".to_owned()
                },
            ],
        }))
    );
    assert!(
        took >= Duration::from_millis(500) && took < Duration::from_millis(1500),
        "accepted after {took:?}"
    );
    // PAM got the configured service, the account, the client's address.
    assert_eq!(
        *world.pam.calls.lock().unwrap(),
        [Call {
            service: "openseat".to_owned(),
            user: "member".to_owned(),
            rhost: "192.0.2.7".to_owned(),
            right_password: true,
        }]
    );
    let log = world.log_text();
    assert!(log.contains("\"event\":\"accepted\""), "{log}");
    assert!(!log.contains(PASSWORD), "{log}");
}

#[test]
fn every_refusal_comes_at_the_fixed_time_after_the_request() {
    let world = World::standard();
    let cases: &[(&str, &str, &str)] = &[
        ("wrong password", "member", "wrong-password"),
        ("empty password", "member", ""),
        ("zero byte in the password", "member", "Correct\0Horse"),
        ("unknown account", "nosuchuser", PASSWORD),
        ("name breaking the rule", "-member", PASSWORD),
        ("name with a space", "mem ber", PASSWORD),
        ("root", "root", PASSWORD),
        ("ROOT", "ROOT", PASSWORD),
        ("an openseat- name", "openseat-u61184", PASSWORD),
        ("outside allowed_groups", "outsider", PASSWORD),
        ("nologin shell", "nologin", PASSWORD),
        ("false shell", "falseshell", PASSWORD),
        ("below min_uid", "system", PASSWORD),
        ("systemd-homed", "homed", PASSWORD),
        ("dynamic users", "dynamic", PASSWORD),
        ("nobody's id", "nobody2", PASSWORD),
        ("above max_uid", "directory", PASSWORD),
        ("uid 0 under another name", "zero", PASSWORD),
        ("more than 1024 groups", "many", PASSWORD),
        ("account expired", "expired", PASSWORD),
        ("password must be changed", "must-change", PASSWORD),
        ("PAM turned it into another account", "turncoat", PASSWORD),
        ("PAM lost the user name", "lost", PASSWORD),
        (
            "PAM turned it into another name of the same uid",
            "aliased",
            PASSWORD,
        ),
        ("the directory fails", "broken", PASSWORD),
        ("another name of an id", "alias", PASSWORD),
        ("in sudo", "sudoer", PASSWORD),
        ("in wheel", "wheeler", PASSWORD),
        ("in adm", "logreader", PASSWORD),
        ("in admin", "admin1", PASSWORD),
        ("in root's group", "rootgroup", PASSWORD),
        ("wheel as the primary group", "primarywheel", PASSWORD),
    ];
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = cases
            .iter()
            .map(|(case, user, password)| {
                let world = &world;
                scope.spawn(move || (*case, world.ask(user, password)))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (case, (answer, took)) in results {
        assert_refused_at_the_fixed_time(case, answer, took);
    }
    // PAM was asked only where the checks before it passed.
    let mut asked: Vec<String> = world
        .pam
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.user.clone())
        .collect();
    asked.sort();
    assert_eq!(
        asked,
        [
            "aliased",
            "expired",
            "lost",
            "member",
            "must-change",
            "turncoat"
        ]
    );
    let log = world.log_text();
    assert!(!log.contains(PASSWORD), "{log}");
    assert!(!log.contains("wrong-password"), "{log}");
    // PAM's result is logged by name, with the client's address.
    assert!(log.contains("NewAuthTokRequired"), "{log}");
    assert!(log.contains("192.0.2.7"), "{log}");
    // A name that is no account is not kept.
    assert!(!log.contains("nosuchuser"), "{log}");
    // The reasons of the new refusals are logged.
    assert!(log.contains("belongs to another name too"), "{log}");
    assert!(log.contains("group of administrators"), "{log}");
    for admin in [
        "sudoer",
        "wheeler",
        "logreader",
        "admin1",
        "rootgroup",
        "primarywheel",
    ] {
        assert!(
            log.contains(&format!("\"user\":\"{admin}\"")),
            "{admin}: {log}"
        );
    }
}

#[test]
fn allow_admin_accounts_admits_the_administrators() {
    let world = World::new(Config {
        allow_admin_accounts: true,
        ..Config::default()
    });
    let cases = [
        "sudoer",
        "wheeler",
        "logreader",
        "admin1",
        "rootgroup",
        "primarywheel",
    ];
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = cases
            .iter()
            .map(|user| {
                let world = &world;
                scope.spawn(move || (*user, world.ask(user, PASSWORD).0))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (user, answer) in results {
        assert!(
            matches!(answer, Some(Answer::Accepted(_))),
            "{user}: {answer:?}"
        );
    }
}

#[test]
fn one_check_at_a_time_for_each_account() {
    let mut world = World::standard();
    world.pam.delay = Duration::from_secs(1);
    let world = &world;
    let (first, second, other) = std::thread::scope(|scope| {
        let first = scope.spawn(|| world.ask("member", "wrong-1"));
        // Within the first's PAM call, and after it, while its answer
        // waits for the fixed time: the lock is held until it is written.
        std::thread::sleep(Duration::from_millis(300));
        let second = scope.spawn(|| world.ask("member", PASSWORD));
        std::thread::sleep(Duration::from_millis(1200));
        let third = scope.spawn(|| world.ask("member", PASSWORD));
        // Another account is not held back.
        let other = scope.spawn(|| world.ask("expired", PASSWORD));
        let (second, third) = (second.join().unwrap(), third.join().unwrap());
        assert_refused_at_the_fixed_time("the third", third.0, third.1);
        (first.join().unwrap(), second, other.join().unwrap())
    });
    assert_refused_at_the_fixed_time("the first", first.0, first.1);
    // The right password, refused: the account was being checked.
    assert_refused_at_the_fixed_time("the second", second.0, second.1);
    assert_refused_at_the_fixed_time("another account", other.0, other.1);
    let calls = world.pam.calls.lock().unwrap().clone();
    let member_calls = calls.iter().filter(|c| c.user == "member").count();
    assert_eq!(member_calls, 1, "{calls:?}");
    assert!(calls.iter().any(|c| c.user == "expired"), "{calls:?}");
    let log = world.log_text();
    assert!(
        log.contains("another check of the account is going on"),
        "{log}"
    );
    // Once the answer is written, the lock is free.
    let (answer, _) = world.ask("member", PASSWORD);
    assert!(matches!(answer, Some(Answer::Accepted(_))), "{answer:?}");
}

#[test]
fn a_slow_pam_is_answered_when_it_ends() {
    let mut world = World::standard();
    let delay = REFUSAL_AFTER + Duration::from_millis(500);
    world.pam.delay = delay;
    let (answer, took) = world.ask("member", "wrong");
    assert_eq!(answer, Some(Answer::Refused));
    assert!(
        took >= delay && took < delay + Duration::from_millis(700),
        "{took:?}"
    );
    // The delay is logged, with the account, which PAM was asked about.
    let late = world.records_of(Event::Late);
    assert_eq!(late.len(), 1, "{late:?}");
    assert_eq!(late[0].user.as_deref(), Some("member"));
    let millis: u64 = late[0]
        .message
        .split_whitespace()
        .nth(4)
        .and_then(|m| m.parse().ok())
        .unwrap_or_else(|| panic!("{}", late[0].message));
    assert!((450..1200).contains(&millis), "{}", late[0].message);
    // A refusal on time is not reported late.
    let world = World::standard();
    let (answer, _) = world.ask("nosuchuser", PASSWORD);
    assert_eq!(answer, Some(Answer::Refused));
    assert!(world.records_of(Event::Late).is_empty());
}

#[test]
fn a_missing_or_unsafe_pam_service_file_closes_the_connection_without_an_answer() {
    let mut world = World::standard();
    world.pam.unready = Some("the PAM service's file is missing".to_owned());
    let (answer, took) = world.exchange(HUB_UID, &authenticate("member", PASSWORD), false);
    assert!(answer.is_empty(), "{answer:?}");
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert!(world.pam.calls.lock().unwrap().is_empty());
    let startup = world.records_of(Event::Startup);
    assert_eq!(startup.len(), 1, "{startup:?}");
    assert!(startup[0].message.contains("service's file"), "{startup:?}");
}

#[test]
fn groups_whose_names_have_control_characters_are_left_out_and_counted() {
    let world = World::standard();
    let Some(Answer::Accepted(account)) = world.ask("oddgroups", PASSWORD).0 else {
        panic!("not accepted");
    };
    let names: Vec<&str> = account.groups.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(names, ["oddgroups", "analysts"]);
    let accepted = world.records_of(Event::Accepted);
    assert!(
        accepted[0].message.contains("2 of its groups left out"),
        "{accepted:?}"
    );
}

#[test]
fn the_configuration_opens_what_it_names_and_nothing_else() {
    let world = World::new(Config {
        max_uid: 2_147_483_647,
        allow_nologin_shell: true,
        report_groups: vec!["analysts".to_owned()],
        ..Config::default()
    });
    let cases = [
        "directory",
        "nologin",
        "outsider",
        "homed",
        "dynamic",
        "system",
    ];
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = cases
            .iter()
            .map(|user| {
                let world = &world;
                scope.spawn(move || (*user, world.ask(user, PASSWORD).0))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (user, answer) in results {
        match user {
            // A wide max_uid; a nologin shell allowed; no allowed_groups.
            "directory" | "nologin" | "outsider" => {
                let Some(Answer::Accepted(account)) = answer else {
                    panic!("{user} was not accepted: {answer:?}");
                };
                // Only the groups of report_groups.
                assert!(
                    account.groups.iter().all(|g| g.name == "analysts"),
                    "{user}: {account:?}"
                );
            }
            // Refused whatever max_uid says.
            _ => assert_eq!(answer, Some(Answer::Refused), "{user}"),
        }
    }
    let homed = World::new(Config {
        max_uid: 2_147_483_647,
        allow_homed: true,
        ..Config::default()
    });
    assert!(matches!(
        homed.ask("homed", PASSWORD).0,
        Some(Answer::Accepted(_))
    ));
    assert_eq!(homed.ask("dynamic", PASSWORD).0, Some(Answer::Refused));
}

#[test]
fn a_group_without_a_name_is_left_out() {
    let world = World::standard();
    let Some(Answer::Accepted(account)) = world.ask("nameless", PASSWORD).0 else {
        panic!("not accepted");
    };
    assert!(account.groups.iter().all(|g| g.gid != 7777), "{account:?}");
    assert!(account.groups.iter().any(|g| g.name == "analysts"));
}

#[test]
fn malformed_oversized_and_truncated_requests_close_the_connection_at_once() {
    let world = World::standard();
    let good = authenticate("member", PASSWORD);
    let mut long_user = vec![1, 1];
    long_user.extend_from_slice(&65u16.to_be_bytes());
    let mut long_password = vec![1, 1, 0, 1, b'a'];
    long_password.extend_from_slice(&513u16.to_be_bytes());
    let mut trailing = good.clone();
    trailing.push(0);
    let mut not_an_address = vec![1, 1, 0, 1, b'a', 0, 1, b'p', 0, 4];
    not_an_address.extend_from_slice(b"host");
    let oversized = vec![1u8; limits::MAX_REQUEST * 4];
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("nothing", vec![]),
        ("unknown kind", vec![1, 9]),
        ("user name of 65 bytes", long_user),
        ("empty user name", vec![1, 1, 0, 0]),
        ("password of 513 bytes", long_password),
        ("bytes after the request", trailing),
        ("client address that is no address", not_an_address),
        ("oversized", oversized),
        ("truncated", good[..good.len() - 3].to_vec()),
        ("version request with more", vec![1, 2, 0]),
    ];
    for (case, bytes) in cases {
        let (answer, took) = world.exchange(HUB_UID, &bytes, true);
        assert!(answer.is_empty(), "{case}: answered {answer:?}");
        assert!(
            took < Duration::from_secs(1),
            "{case}: closed after {took:?}"
        );
    }
    assert!(world.pam.calls.lock().unwrap().is_empty());
    let log = world.log_text();
    assert!(!log.contains(PASSWORD), "{log}");
}

#[test]
fn a_silent_caller_is_dropped_after_five_seconds() {
    let world = World::standard();
    let good = authenticate("member", PASSWORD);
    let started = Instant::now();
    // Half a request, then silence with the connection open.
    let (mut client, server) = UnixStream::pair().unwrap();
    let answer = std::thread::scope(|scope| {
        scope.spawn(|| serve_as(server, HUB_UID, &world.setup()));
        client.write_all(&good[..5]).unwrap();
        let mut answer = Vec::new();
        let _ = client.read_to_end(&mut answer);
        answer
    });
    let took = started.elapsed();
    assert!(answer.is_empty());
    assert!(
        took >= Duration::from_millis(4900) && took < Duration::from_millis(6000),
        "{took:?}"
    );
    assert!(world.pam.calls.lock().unwrap().is_empty());
}

#[test]
fn another_version_and_a_version_request_are_answered_at_once() {
    let world = World::standard();
    for bytes in [&[2u8, 1][..], &[2], &[0, 1, 0, 5], &[255], &[1, 2]] {
        let (answer, took) = world.exchange(HUB_UID, bytes, true);
        assert_eq!(
            decode_answer(&answer),
            Ok(Answer::Versions {
                oldest: 1,
                newest: 1
            }),
            "{bytes:?}"
        );
        assert!(took < Duration::from_millis(500), "{took:?}");
    }
}

#[test]
fn a_caller_that_is_not_the_hubs_user_is_closed_before_anything_is_read() {
    let world = World::standard();
    for caller in [0, 1000, HUB_UID + 1] {
        let (answer, took) = world.exchange(caller, &authenticate("member", PASSWORD), false);
        assert!(answer.is_empty(), "{caller}");
        assert!(took < Duration::from_millis(500), "{took:?}");
    }
    assert!(world.pam.calls.lock().unwrap().is_empty());
    let log = world.log_text();
    assert!(log.contains("only the Hub's user"), "{log}");
}

#[test]
fn the_caller_is_taken_from_the_socket() {
    // This process is the peer of a socket pair. It is not the Hub's user
    // of the fake database (990), unless the tests run as that id.
    let me = rustix::process::getuid().as_raw();
    assert_ne!(
        me, HUB_UID,
        "run the tests as another user than id {HUB_UID}"
    );
    let world = World::standard();
    let (mut client, server) = UnixStream::pair().unwrap();
    assert_eq!(openseat_pam::peer_uid(&server).unwrap(), me);
    let answer = std::thread::scope(|scope| {
        scope.spawn(|| serve(server, &world.setup()));
        let _ = client.write_all(&authenticate("member", PASSWORD));
        let mut answer = Vec::new();
        let _ = client.read_to_end(&mut answer);
        answer
    });
    assert!(answer.is_empty());
    assert!(world.pam.calls.lock().unwrap().is_empty());
}

#[test]
fn a_hub_user_that_is_root_or_missing_serves_nobody() {
    for hub_user in ["zero", "missing"] {
        let world = World::new(Config {
            hub_user: hub_user.to_owned(),
            ..Config::default()
        });
        for caller in [0, HUB_UID] {
            let (answer, _) = world.exchange(caller, &authenticate("member", PASSWORD), false);
            assert!(answer.is_empty(), "{hub_user} {caller}");
        }
        let records = world.records.lock().unwrap();
        assert!(
            records.iter().all(|r| r.event == Event::Startup),
            "{records:?}"
        );
    }
}

#[test]
fn a_configuration_another_user_may_write_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let me = rustix::process::getuid().as_raw();
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let file = dir.path().join("pam.toml");
    std::fs::write(&file, "min_uid = 1000\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(Config::read(&file, me).is_err());
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Config::read(&file, me).is_ok());
    // A file that lowers a floor is refused, not clamped.
    std::fs::write(&file, "min_uid = 500\n").unwrap();
    assert!(Config::read(&file, me).is_err());
}

/// The child half of the watchdog test: serves a request whose PAM never
/// returns, with a watchdog of one second. It must be killed.
const WATCHDOG_CHILD: &str = "OPENSEAT_PAM_TEST_WATCHDOG_CHILD";

#[test]
fn the_watchdog_kills_the_process_whatever_pam_is_doing() {
    if std::env::var_os(WATCHDOG_CHILD).is_some() {
        let mut world = World::standard();
        world.pam.delay = Duration::from_secs(30);
        world.timing.watchdog = Some(Duration::from_secs(1));
        // Served on standard input, as the program is.
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(&authenticate("member", PASSWORD)).unwrap();
        serve_as(server, HUB_UID, &world.setup());
        // Not reached when the watchdog works.
        std::process::exit(0);
    }
    let started = Instant::now();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "the_watchdog_kills_the_process_whatever_pam_is_doing",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(WATCHDOG_CHILD, "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(9), "{status:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
}
